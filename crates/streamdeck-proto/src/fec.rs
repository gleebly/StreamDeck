use crate::MAX_SHARD_PAYLOAD;
use anyhow::{Result, bail};
use reed_solomon_erasure::galois_8::ReedSolomon;
use std::collections::HashMap;

/// GF(256) supports at most 255 total shards per Reed-Solomon block.
/// Using max 160 data shards per stripe leaves ample room for up to 35%+ parity (<= 220 total shards/block)
/// while guaranteeing `shard_size` NEVER exceeds `MAX_SHARD_PAYLOAD` (1140 bytes — zero IP/Tailscale fragmentation!).
const MAX_BLOCK_DATA_SHARDS: usize = 160;
const MAX_BLOCK_TOTAL_SHARDS: usize = 250;
const MAX_CACHED_CODECS: usize = 512;

/// Parity shards needed to ride out packet loss rate `loss` on a frame of `data_shards`.
///
/// Expected losses plus two standard deviations, with the variance widened because Wi-Fi drops packets in
/// short runs. Unlike a fixed percentage this spends little on large frames, where losses average out, and
/// enough on small ones, where a single burst is fatal. What still slips through is retransmitted.
pub fn parity_for(data_shards: usize, loss: f32, keyframe: bool) -> usize {
    if !loss.is_finite() || loss <= 0.0 || data_shards == 0 {
        return 0;
    }
    const BURST: f32 = 2.2;
    let loss = if keyframe { (loss * 2.0).max(0.01) } else { loss };
    if data_shards <= 4 && !keyframe && loss < 0.01 {
        return 1;
    }
    let blocks = data_shards.div_ceil(MAX_BLOCK_DATA_SHARDS);
    let mean = data_shards as f32 / blocks as f32 * loss;
    let per_block = (mean + 2.0 * (mean * BURST).sqrt() + 1.0).ceil() as usize;
    blocks * per_block.clamp(2, MAX_BLOCK_TOTAL_SHARDS - MAX_BLOCK_DATA_SHARDS)
}

/// Describes one Reed-Solomon FEC stripe inside a frame.
#[derive(Debug, Clone, Copy)]
pub struct FecStripe {
    pub data_offset: usize,
    pub data_count: usize,
    pub parity_offset: usize,
    pub parity_count: usize,
}

/// Computes deterministic stripe layout for any `(data_shards, parity_shards)`.
/// - For normal frames (`data_shards <= 160` and `data_shards + parity_shards <= 250`): 1 single block.
/// - For huge keyframes (`data_shards > 160`): splits cleanly into `B` balanced stripes so NO shard ever exceeds MTU!
pub fn compute_stripes(data_shards: usize, parity_shards: usize) -> Vec<FecStripe> {
    if data_shards == 0 {
        return Vec::new();
    }
    let Some(total_shards) = data_shards.checked_add(parity_shards) else {
        return Vec::new();
    };
    let num_blocks =
        if data_shards <= MAX_BLOCK_DATA_SHARDS && total_shards <= MAX_BLOCK_TOTAL_SHARDS {
            1
        } else {
            let by_data = data_shards.div_ceil(MAX_BLOCK_DATA_SHARDS);
            let by_total = total_shards.div_ceil(MAX_BLOCK_TOTAL_SHARDS);
            by_data.max(by_total).min(data_shards)
        };

    let d_base = data_shards / num_blocks;
    let d_rem = data_shards % num_blocks;
    let p_base = parity_shards / num_blocks;
    let p_rem = parity_shards % num_blocks;

    let mut stripes = Vec::with_capacity(num_blocks);
    let mut d_off = 0usize;
    let mut p_off = data_shards;
    for b in 0..num_blocks {
        let dc = d_base + usize::from(b < d_rem);
        let pc = p_base + usize::from(b < p_rem);
        stripes.push(FecStripe {
            data_offset: d_off,
            data_count: dc,
            parity_offset: p_off,
            parity_count: pc,
        });
        d_off += dc;
        p_off += pc;
    }
    stripes
}

/// Returns true iff every FEC stripe in this frame has enough shards (data + parity) to decode losslessly.
pub fn is_frame_ready(
    data_shards: usize,
    parity_shards: usize,
    shards: &[Option<Vec<u8>>],
) -> bool {
    let Some(total) = data_shards.checked_add(parity_shards) else {
        return false;
    };
    if data_shards == 0 || shards.len() != total {
        return false;
    }
    if data_shards <= MAX_BLOCK_DATA_SHARDS && total <= MAX_BLOCK_TOTAL_SHARDS {
        let present = shards.iter().filter(|s| s.is_some()).count();
        return present >= data_shards;
    }
    for st in compute_stripes(data_shards, parity_shards) {
        let d_present = shards[st.data_offset..st.data_offset + st.data_count]
            .iter()
            .filter(|s| s.is_some())
            .count();
        if d_present == st.data_count {
            continue;
        }
        let p_present = shards[st.parity_offset..st.parity_offset + st.parity_count]
            .iter()
            .filter(|s| s.is_some())
            .count();
        if d_present + p_present < st.data_count {
            return false;
        }
    }
    true
}

/// `is_frame_ready` for a frame whose received shards are marked in `present` (one flag per shard).
pub fn is_frame_ready_mask(data_shards: usize, parity_shards: usize, present: &[bool]) -> bool {
    let Some(total) = data_shards.checked_add(parity_shards) else {
        return false;
    };
    if data_shards == 0 || present.len() != total {
        return false;
    }
    let count = |range: &[bool]| range.iter().filter(|&&p| p).count();
    if data_shards <= MAX_BLOCK_DATA_SHARDS && total <= MAX_BLOCK_TOTAL_SHARDS {
        return count(present) >= data_shards;
    }
    for st in compute_stripes(data_shards, parity_shards) {
        let d_present = count(&present[st.data_offset..st.data_offset + st.data_count]);
        if d_present == st.data_count {
            continue;
        }
        let p_present = count(&present[st.parity_offset..st.parity_offset + st.parity_count]);
        if d_present + p_present < st.data_count {
            return false;
        }
    }
    true
}

/// Caches Reed-Solomon codecs by `(data_shards, parity_shards)` to eliminate per-frame matrix rebuilds.
#[derive(Default)]
pub struct FecCodecCache {
    cache: HashMap<(usize, usize), ReedSolomon>,
}

impl FecCodecCache {
    pub fn new() -> Self {
        Self {
            cache: HashMap::new(),
        }
    }

    fn get(&mut self, data: usize, parity: usize) -> Result<&ReedSolomon> {
        if data == 0 || parity == 0 || data.saturating_add(parity) > 255 {
            bail!("invalid ReedSolomon dimensions ({data}, {parity})");
        }
        let key = (data, parity);
        if !self.cache.contains_key(&key) && self.cache.len() >= MAX_CACHED_CODECS {
            self.cache.clear();
        }
        match self.cache.entry(key) {
            std::collections::hash_map::Entry::Occupied(e) => Ok(e.into_mut()),
            std::collections::hash_map::Entry::Vacant(e) => {
                let rs = ReedSolomon::new(data, parity).map_err(|err| {
                    anyhow::anyhow!("ReedSolomon({data}, {parity}) init failed: {err}")
                })?;
                Ok(e.insert(rs))
            }
        }
    }

    /// Splits a frame into equally sized data shards (never above the MTU-safe `MAX_SHARD_PAYLOAD`) plus
    /// `parity_shards` Reed-Solomon shards. Equal sizes mean no padded last shard and proportionally small
    /// parity, which matters at low bitrates where a frame is only a handful of packets.
    pub fn encode_frame(&mut self, frame: &[u8], parity_shards: usize) -> Result<(u16, u16, Vec<Vec<u8>>)> {
        self.encode_frame_with_headroom(frame, parity_shards, 0)
    }

    /// Same as `encode_frame`, but every shard starts with `headroom` zero bytes before its `shard_size` bytes of
    /// payload, so the sender can write a packet header there and send the shard as it is, without a second
    /// allocation or copy. Parity is computed over the payload part only.
    pub fn encode_frame_with_headroom(
        &mut self,
        frame: &[u8],
        parity_shards: usize,
        headroom: usize,
    ) -> Result<(u16, u16, Vec<Vec<u8>>)> {
        self.encode_frame_with_headroom_and_mtu(frame, parity_shards, headroom, MAX_SHARD_PAYLOAD)
    }

    /// Like `encode_frame_with_headroom`, capping each shard's payload at `max_shard_payload` (e.g.
    /// `REMOTE_SHARD_PAYLOAD` on Tailscale/WAN so outer WireGuard+IPv6 stays under the 1280-byte IPv6 min MTU).
    pub fn encode_frame_with_headroom_and_mtu(
        &mut self,
        frame: &[u8],
        parity_shards: usize,
        headroom: usize,
        max_shard_payload: usize,
    ) -> Result<(u16, u16, Vec<Vec<u8>>)> {
        if frame.is_empty() {
            bail!("cannot FEC-encode empty frame");
        }
        let max_payload = max_shard_payload.clamp(256, MAX_SHARD_PAYLOAD);
        let data_shards = frame.len().div_ceil(max_payload);
        if data_shards > 4096 {
            bail!("frame too large ({} bytes)", frame.len());
        }
        let Some(total_shards) = data_shards.checked_add(parity_shards) else {
            bail!("too many parity shards ({parity_shards})");
        };
        if parity_shards > u16::MAX as usize || total_shards > u16::MAX as usize {
            bail!("too many total shards ({data_shards} + {parity_shards})");
        }
        let shard_size = frame.len().div_ceil(data_shards);
        let Some(buf_len) = headroom.checked_add(shard_size) else {
            bail!("shard headroom too large ({headroom})");
        };

        let mut shards: Vec<Vec<u8>> = Vec::with_capacity(total_shards);
        for i in 0..data_shards {
            let start = (i * shard_size).min(frame.len());
            let end = ((i + 1) * shard_size).min(frame.len());
            let mut s = vec![0u8; buf_len];
            s[headroom..headroom + (end - start)].copy_from_slice(&frame[start..end]);
            shards.push(s);
        }

        if parity_shards == 0 {
            return Ok((data_shards as u16, 0, shards));
        }

        let stripes = compute_stripes(data_shards, parity_shards);
        if stripes
            .iter()
            .any(|st| st.data_count == 0 || st.data_count + st.parity_count > 255)
        {
            bail!("invalid FEC stripe layout for ({data_shards}, {parity_shards})");
        }
        shards.resize_with(total_shards, || vec![0u8; buf_len]);

        // Single Reed-Solomon block (all but huge keyframes): parity is written in place over every shard.
        if stripes.len() == 1 {
            let rs = self.get(data_shards, parity_shards)?;
            let mut payloads: Vec<&mut [u8]> =
                shards.iter_mut().map(|s| &mut s[headroom..]).collect();
            rs.encode(&mut payloads)
                .map_err(|e| anyhow::anyhow!("FEC encode failed: {e}"))?;
            return Ok((data_shards as u16, parity_shards as u16, shards));
        }

        // Striped keyframe: each stripe's parity is computed in place from its data shards, without cloning them.
        let (data, parity) = shards.split_at_mut(data_shards);
        for st in stripes {
            if st.parity_count == 0 {
                continue;
            }
            let block_data: Vec<&[u8]> = data[st.data_offset..st.data_offset + st.data_count]
                .iter()
                .map(|s| &s[headroom..])
                .collect();
            let parity_start = st.parity_offset - data_shards;
            let mut block_parity: Vec<&mut [u8]> = parity
                [parity_start..parity_start + st.parity_count]
                .iter_mut()
                .map(|s| &mut s[headroom..])
                .collect();
            let rs = self.get(st.data_count, st.parity_count)?;
            rs.encode_sep(&block_data, &mut block_parity)
                .map_err(|e| anyhow::anyhow!("FEC encode failed: {e}"))?;
        }

        Ok((data_shards as u16, parity_shards as u16, shards))
    }

    /// Reconstructs the original frame once all FEC stripes have enough shards.
    /// Returns `(frame_bytes, was_fec_recovered)`.
    pub fn decode_frame(
        &mut self,
        data_shards: usize,
        parity_shards: usize,
        frame_len: usize,
        shards: &mut [Option<Vec<u8>>],
    ) -> Result<(Vec<u8>, bool)> {
        if data_shards == 0 || frame_len == 0 {
            bail!("invalid frame geometry (data_shards={data_shards}, frame_len={frame_len})");
        }
        let max_len = data_shards.saturating_mul(MAX_SHARD_PAYLOAD);
        if frame_len > max_len {
            bail!("frame_len {frame_len} exceeds max {max_len} for {data_shards} shards");
        }
        let Some(total) = data_shards.checked_add(parity_shards) else {
            bail!("shard count overflow");
        };
        if shards.len() != total {
            bail!(
                "shard slot mismatch: got {}, expected {}",
                shards.len(),
                total
            );
        }

        let all_data_present = shards[..data_shards].iter().all(|s| s.is_some());
        let mut recovered = false;

        if !all_data_present {
            if parity_shards == 0 {
                bail!("missing data shards with no FEC parity");
            }
            let stripes = compute_stripes(data_shards, parity_shards);
            for st in stripes {
                let d_present = shards[st.data_offset..st.data_offset + st.data_count]
                    .iter()
                    .filter(|s| s.is_some())
                    .count();
                if d_present == st.data_count {
                    continue;
                }
                if st.parity_count == 0 {
                    bail!("missing data shard in stripe with no parity");
                }
                let p_present = shards[st.parity_offset..st.parity_offset + st.parity_count]
                    .iter()
                    .filter(|s| s.is_some())
                    .count();
                if d_present + p_present < st.data_count {
                    bail!(
                        "not enough shards in stripe ({}/{})",
                        d_present + p_present,
                        st.data_count
                    );
                }
                let mut block: Vec<Option<Vec<u8>>> =
                    Vec::with_capacity(st.data_count + st.parity_count);
                for slot in &mut shards[st.data_offset..st.data_offset + st.data_count] {
                    block.push(slot.take());
                }
                for slot in &mut shards[st.parity_offset..st.parity_offset + st.parity_count] {
                    block.push(slot.take());
                }
                let res = self.get(st.data_count, st.parity_count).and_then(|rs| {
                    rs.reconstruct_data(&mut block)
                        .map_err(|e| anyhow::anyhow!("FEC reconstruct failed: {e}"))
                });
                if let Err(e) = res {
                    // Restore shards so a failed reconstruct never destroys received data.
                    let mut it = block.into_iter();
                    for slot in &mut shards[st.data_offset..st.data_offset + st.data_count] {
                        *slot = it.next().flatten();
                    }
                    for slot in &mut shards[st.parity_offset..st.parity_offset + st.parity_count] {
                        *slot = it.next().flatten();
                    }
                    return Err(e);
                }
                let mut it = block.into_iter();
                for slot in &mut shards[st.data_offset..st.data_offset + st.data_count] {
                    *slot = it.next().flatten();
                }
                for slot in &mut shards[st.parity_offset..st.parity_offset + st.parity_count] {
                    *slot = it.next().flatten();
                }
                recovered = true;
            }
        }

        let total_bytes: usize = shards[..data_shards].iter().try_fold(0usize, |acc, s| {
            let chunk = s
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("missing shard after reconstruct"))?;
            Ok::<usize, anyhow::Error>(acc.saturating_add(chunk.len()))
        })?;
        if total_bytes < frame_len {
            bail!("truncated frame shards: have {total_bytes} bytes, need {frame_len}");
        }

        let mut out = Vec::with_capacity(frame_len);
        for s in &shards[..data_shards] {
            let chunk = s
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("missing shard after reconstruct"))?;
            let remaining = frame_len.saturating_sub(out.len());
            if remaining == 0 {
                break;
            }
            let take = remaining.min(chunk.len());
            out.extend_from_slice(&chunk[..take]);
        }

        Ok((out, recovered))
    }

    /// Reassembles a frame from `slab`, which holds all `data_shards + parity_shards` shards back to back,
    /// `frame_len.div_ceil(data_shards)` bytes each, with `present` marking those that arrived.
    ///
    /// When every data shard arrived the slab itself is returned, cut to `frame_len`: no copy, no allocation.
    /// Otherwise the missing data shards of each incomplete stripe are reconstructed straight into the slab.
    /// Returns `(frame_bytes, was_fec_recovered)`.
    pub fn decode_slab(
        &mut self,
        data_shards: usize,
        parity_shards: usize,
        frame_len: usize,
        mut slab: Vec<u8>,
        present: &mut [bool],
    ) -> Result<(Vec<u8>, bool)> {
        if data_shards == 0 || frame_len == 0 {
            bail!("invalid frame geometry (data_shards={data_shards}, frame_len={frame_len})");
        }
        let max_len = data_shards.saturating_mul(MAX_SHARD_PAYLOAD);
        if frame_len > max_len {
            bail!("frame_len {frame_len} exceeds max {max_len} for {data_shards} shards");
        }
        let shard_size = frame_len.div_ceil(data_shards);
        let Some(total) = data_shards.checked_add(parity_shards) else {
            bail!("shard count overflow");
        };
        if present.len() != total {
            bail!(
                "shard slot mismatch: got {}, expected {total}",
                present.len()
            );
        }
        let Some(slab_len) = total.checked_mul(shard_size) else {
            bail!("slab size overflow ({total} x {shard_size})");
        };
        if slab.len() != slab_len {
            bail!("slab is {} bytes, expected {slab_len}", slab.len());
        }

        if present[..data_shards].iter().all(|&p| p) {
            slab.truncate(frame_len);
            return Ok((slab, false));
        }
        if parity_shards == 0 {
            bail!("missing data shards with no FEC parity");
        }

        let (data_area, parity_area) = slab.split_at_mut(data_shards * shard_size);
        for st in compute_stripes(data_shards, parity_shards) {
            let data_range = st.data_offset..st.data_offset + st.data_count;
            let parity_range = st.parity_offset..st.parity_offset + st.parity_count;
            let d_present = present[data_range.clone()].iter().filter(|&&p| p).count();
            if d_present == st.data_count {
                continue;
            }
            if st.parity_count == 0 {
                bail!("missing data shard in stripe with no parity");
            }
            let p_present = present[parity_range.clone()].iter().filter(|&&p| p).count();
            if d_present + p_present < st.data_count {
                bail!(
                    "not enough shards in stripe ({}/{})",
                    d_present + p_present,
                    st.data_count
                );
            }
            let parity_bytes = (st.parity_offset - data_shards) * shard_size..;
            let mut block: Vec<(&mut [u8], bool)> = data_area
                [st.data_offset * shard_size..(st.data_offset + st.data_count) * shard_size]
                .chunks_exact_mut(shard_size)
                .chain(
                    parity_area[parity_bytes]
                        .chunks_exact_mut(shard_size)
                        .take(st.parity_count),
                )
                .zip(
                    present[data_range.clone()]
                        .iter()
                        .chain(&present[parity_range])
                        .copied(),
                )
                .collect();
            self.get(st.data_count, st.parity_count)?
                .reconstruct_data(&mut block)
                .map_err(|e| anyhow::anyhow!("FEC reconstruct failed: {e}"))?;
            present[data_range].fill(true);
        }

        slab.truncate(frame_len);
        Ok((slab, true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pre-headroom encoder: per-stripe Reed-Solomon over cloned data shards, kept here as an independent
    /// reference for the in-place one.
    fn reference_shards(frame: &[u8], parity: usize) -> (usize, Vec<Vec<u8>>) {
        let k = frame.len().div_ceil(MAX_SHARD_PAYLOAD);
        let size = frame.len().div_ceil(k);
        let mut shards: Vec<Vec<u8>> = (0..k)
            .map(|i| {
                let mut s = vec![0u8; size];
                let chunk = &frame[(i * size).min(frame.len())..((i + 1) * size).min(frame.len())];
                s[..chunk.len()].copy_from_slice(chunk);
                s
            })
            .collect();
        let mut parity_shards = Vec::new();
        for st in compute_stripes(k, parity)
            .into_iter()
            .filter(|st| st.parity_count > 0)
        {
            let mut block: Vec<Vec<u8>> =
                shards[st.data_offset..st.data_offset + st.data_count].to_vec();
            block.resize(st.data_count + st.parity_count, vec![0u8; size]);
            ReedSolomon::new(st.data_count, st.parity_count)
                .unwrap()
                .encode(&mut block)
                .unwrap();
            parity_shards.extend(block.into_iter().skip(st.data_count));
        }
        shards.extend(parity_shards);
        (k, shards)
    }

    /// The datagram layout as `encode_video_shard` wrote it before sharing `write_video_shard_header`.
    fn reference_datagram(
        session_id: u32,
        hdr: &crate::packet::VideoShardHeader,
        payload: &[u8],
    ) -> Vec<u8> {
        use crate::packet::{PacketType, write_header};
        let mut buf = Vec::new();
        write_header(&mut buf, PacketType::VideoShard, session_id);
        buf.extend_from_slice(&hdr.frame_id.to_le_bytes());
        buf.extend_from_slice(&hdr.packet_seq.to_le_bytes());
        buf.extend_from_slice(&hdr.send_time_us.to_le_bytes());
        buf.extend_from_slice(&hdr.frame_len.to_le_bytes());
        buf.extend_from_slice(&hdr.shard_idx.to_le_bytes());
        buf.extend_from_slice(&hdr.data_shards.to_le_bytes());
        buf.extend_from_slice(&hdr.parity_shards.to_le_bytes());
        buf.push(hdr.flags);
        buf.extend_from_slice(payload);
        buf
    }

    #[test]
    fn headroom_shards_become_the_same_datagrams_in_place() {
        use crate::VIDEO_SHARD_OVERHEAD;
        use crate::packet::{
            VideoShardHeader, decode_video_shard, encode_video_shard, parse_header,
            write_video_shard_header,
        };

        let normal: Vec<u8> = (0..54_321u32)
            .map(|i| (i.wrapping_mul(7) % 253) as u8)
            .collect();
        let keyframe: Vec<u8> = (0..600_000u32)
            .map(|i| (i.wrapping_mul(31) % 251) as u8)
            .collect();
        for (frame, parity) in [(&normal, 6), (&normal, 0), (&keyframe, 60)] {
            let mut fec = FecCodecCache::new();
            let (k, p, plain) = fec.encode_frame(frame, parity).unwrap();
            let (hk, hp, mut roomy) = fec
                .encode_frame_with_headroom(frame, parity, VIDEO_SHARD_OVERHEAD)
                .unwrap();
            let (ref_k, reference) = reference_shards(frame, parity);
            assert_eq!((k, p), (hk, hp));
            assert_eq!(usize::from(k), ref_k);
            assert_eq!(usize::from(p), parity);
            if frame.len() > 160 * MAX_SHARD_PAYLOAD {
                assert!(
                    compute_stripes(ref_k, parity).len() > 1,
                    "keyframe case must be striped"
                );
            }
            assert_eq!(
                plain, reference,
                "parity differs from the reference encoder"
            );

            for (i, (shard, payload)) in roomy.iter_mut().zip(&plain).enumerate() {
                assert_eq!(shard.len(), VIDEO_SHARD_OVERHEAD + payload.len());
                assert!(shard[..VIDEO_SHARD_OVERHEAD].iter().all(|&b| b == 0));
                let hdr = VideoShardHeader {
                    frame_id: 0xDEAD_0000 + i as u32,
                    packet_seq: u32::MAX - i as u32,
                    send_time_us: 123_456_789,
                    frame_len: frame.len() as u32,
                    shard_idx: i as u16,
                    data_shards: k,
                    parity_shards: p,
                    flags: (i % 2) as u8,
                };
                write_video_shard_header(shard, 0x0102_0304, &hdr);
                let expected = reference_datagram(0x0102_0304, &hdr, payload);
                assert_eq!(*shard, expected, "shard {i}");
                assert_eq!(
                    encode_video_shard(0x0102_0304, &hdr, payload),
                    expected,
                    "shard {i}"
                );
                let (_, session, body) = parse_header(shard).unwrap();
                assert_eq!(session, 0x0102_0304);
                let (decoded, body_payload) = decode_video_shard(body).unwrap();
                assert_eq!(
                    (decoded.shard_idx, decoded.frame_id),
                    (hdr.shard_idx, hdr.frame_id)
                );
                assert_eq!(body_payload, &payload[..]);
            }
        }
    }

    /// `frame` encoded and laid out as the client's slab, with `dropped` shards zeroed and marked missing.
    fn slab_for(
        frame: &[u8],
        parity: usize,
        dropped: &[usize],
    ) -> (usize, usize, Vec<u8>, Vec<bool>) {
        let (k, p, shards) = FecCodecCache::new().encode_frame(frame, parity).unwrap();
        let mut present = vec![true; shards.len()];
        let mut slab = Vec::with_capacity(shards.iter().map(Vec::len).sum());
        for (i, s) in shards.iter().enumerate() {
            if dropped.contains(&i) {
                present[i] = false;
                slab.extend(std::iter::repeat_n(0u8, s.len()));
            } else {
                slab.extend_from_slice(s);
            }
        }
        (usize::from(k), usize::from(p), slab, present)
    }

    #[test]
    fn decode_slab_hands_over_the_slab_itself_when_nothing_is_missing() {
        let original: Vec<u8> = (0..12_345).map(|i| (i % 251) as u8).collect();
        // Parity shards may still be missing: they are not part of the frame.
        let (k, p, slab, mut present) = slab_for(&original, 3, &[11, 12]);
        let ptr = slab.as_ptr();
        let capacity = slab.capacity();
        assert!(is_frame_ready_mask(k, p, &present));
        let (frame, recovered) = FecCodecCache::new()
            .decode_slab(k, p, original.len(), slab, &mut present)
            .unwrap();
        assert!(!recovered);
        assert_eq!(
            frame.as_ptr(),
            ptr,
            "the frame must be the slab, not a copy"
        );
        assert_eq!(frame.capacity(), capacity);
        assert_eq!(frame, original);
    }

    #[test]
    fn decode_slab_recovers_dropped_shards_in_place() {
        let original: Vec<u8> = (0..12_345).map(|i| (i % 251) as u8).collect();
        let (k, p, slab, mut present) = slab_for(&original, 3, &[0, 3, 7]);
        assert!(is_frame_ready_mask(k, p, &present));
        let ptr = slab.as_ptr();
        let (frame, recovered) = FecCodecCache::new()
            .decode_slab(k, p, original.len(), slab, &mut present)
            .unwrap();
        assert!(recovered);
        assert_eq!(frame.as_ptr(), ptr);
        assert_eq!(frame, original);
        assert!(present[..k].iter().all(|&x| x));

        // Too many lost: not ready, and decoding fails instead of inventing bytes.
        let (k, p, slab, mut present) = slab_for(&original, 3, &[0, 1, 2, 3]);
        assert!(!is_frame_ready_mask(k, p, &present));
        assert!(
            FecCodecCache::new()
                .decode_slab(k, p, original.len(), slab, &mut present)
                .is_err()
        );
    }

    #[test]
    fn decode_slab_recovers_dropped_shards_across_keyframe_stripes() {
        let original: Vec<u8> = (0..600_000).map(|i| ((i * 31) % 251) as u8).collect();
        let dropped = [0, 5, 140, 155, 290, 310, 450, 490, 527];
        let (k, p, slab, mut present) = slab_for(&original, 60, &dropped);
        assert!(k > 160 && compute_stripes(k, p).len() > 1);
        assert!(is_frame_ready_mask(k, p, &present));
        let (frame, recovered) = FecCodecCache::new()
            .decode_slab(k, p, original.len(), slab, &mut present)
            .unwrap();
        assert!(recovered);
        assert_eq!(frame, original);

        // One stripe short is enough to fail, whatever the others have.
        let first = compute_stripes(k, p)[0];
        let lost: Vec<usize> = (0..=first.parity_count).collect();
        let (k, p, slab, mut present) = slab_for(&original, 60, &lost);
        assert!(!is_frame_ready_mask(k, p, &present));
        assert!(
            FecCodecCache::new()
                .decode_slab(k, p, original.len(), slab, &mut present)
                .is_err()
        );
    }

    #[test]
    fn decode_slab_rejects_malformed_geometry() {
        let mut fec = FecCodecCache::new();
        let original = vec![7u8; 5000];
        let (k, p, slab, present) = slab_for(&original, 2, &[]);
        let len = original.len();
        let run = |fec: &mut FecCodecCache, k, p, len, slab: Vec<u8>, mut present: Vec<bool>| {
            fec.decode_slab(k, p, len, slab, &mut present)
        };
        assert!(run(&mut fec, 0, p, len, slab.clone(), present.clone()).is_err());
        assert!(run(&mut fec, k, p, 0, slab.clone(), present.clone()).is_err());
        assert!(
            run(
                &mut fec,
                k,
                p,
                k * MAX_SHARD_PAYLOAD + 1,
                slab.clone(),
                present.clone()
            )
            .is_err()
        );
        assert!(run(&mut fec, k, p, len, slab[1..].to_vec(), present.clone()).is_err());
        assert!(run(&mut fec, k, p, len, slab.clone(), present[1..].to_vec()).is_err());
        assert!(run(&mut fec, k, usize::MAX, len, slab.clone(), present.clone()).is_err());
        let mut no_parity = present.clone();
        no_parity[0] = false;
        assert!(
            run(
                &mut fec,
                k + p,
                0,
                len,
                slab.clone(),
                no_parity[..k + p].to_vec()
            )
            .is_err()
        );
        assert!(!is_frame_ready_mask(0, 0, &[]));
        assert!(!is_frame_ready_mask(k, p, &present[1..]));
        assert_eq!(run(&mut fec, k, p, len, slab, present).unwrap().0, original);
    }

    #[test]
    fn fec_recovers_dropped_shards() {
        let mut fec = FecCodecCache::new();
        let original: Vec<u8> = (0..12_345).map(|i| (i % 251) as u8).collect();
        let (k, p, shards) = fec.encode_frame(&original, 3).unwrap();
        assert_eq!(p, 3);
        assert!(shards.iter().all(|s| s.len() <= MAX_SHARD_PAYLOAD));

        let mut slots: Vec<Option<Vec<u8>>> = shards.into_iter().map(Some).collect();
        slots[0] = None;
        slots[3] = None;
        slots[7] = None;

        assert!(is_frame_ready(k as usize, p as usize, &slots));
        let (decoded, was_recovered) = fec
            .decode_frame(k as usize, p as usize, original.len(), &mut slots)
            .unwrap();
        assert!(was_recovered);
        assert_eq!(decoded, original);
    }

    #[test]
    fn fec_multi_block_stays_strictly_under_mtu_for_huge_keyframes() {
        let mut fec = FecCodecCache::new();
        // 600 KB huge 1080p/4K keyframe -> >520 shards, multi-block striped!
        let original: Vec<u8> = (0..600_000).map(|i| ((i * 31) % 251) as u8).collect();
        let (k, p, shards) = fec.encode_frame(&original, 60).unwrap();
        assert!(k > 500);
        assert_eq!(p, 60);
        // CRITICAL: Every single shard MUST stay <= 1140 bytes (zero Ethernet/IPv6/Tailscale fragmentation!)
        assert!(shards.iter().all(|s| s.len() <= MAX_SHARD_PAYLOAD));

        let mut slots: Vec<Option<Vec<u8>>> = shards.into_iter().map(Some).collect();
        // Drop shards across multiple stripes
        for idx in [0, 5, 140, 155, 290, 310, 450, 490] {
            slots[idx] = None;
        }
        assert!(is_frame_ready(k as usize, p as usize, &slots));

        let (decoded, was_recovered) = fec
            .decode_frame(k as usize, p as usize, original.len(), &mut slots)
            .unwrap();
        assert!(was_recovered);
        assert_eq!(decoded, original);
    }

    #[test]
    fn fec_zero_overhead_on_clean_lan() {
        let mut fec = FecCodecCache::new();
        let original = vec![42u8; 5000];
        let (k, p, shards) = fec.encode_frame(&original, 0).unwrap();
        assert_eq!(p, 0);
        let mut slots: Vec<Option<Vec<u8>>> = shards.into_iter().map(Some).collect();
        let (decoded, was_recovered) = fec
            .decode_frame(k as usize, p as usize, original.len(), &mut slots)
            .unwrap();
        assert!(!was_recovered);
        assert_eq!(decoded, original);
    }

    #[test]
    fn parity_scales_sublinearly_with_frame_size() {
        assert_eq!(parity_for(40, 0.0, false), 0);
        let share = |n: usize, loss: f32| parity_for(n, loss, false) as f32 / n as f32;
        assert!(share(100, 0.035) < share(20, 0.035));
        assert!(share(100, 0.002) < 0.04, "clean Wi-Fi should cost almost nothing");
        assert!(parity_for(8, 0.002, false) >= 2, "a two-packet burst must not kill a small frame");
        assert_eq!(parity_for(3, 0.005, false), 1, "tiny non-keyframes on low loss use 1 parity shard");
        assert!(parity_for(3, 0.005, true) >= 2, "keyframes keep >= 2 parity shards");
        assert!(parity_for(3, 0.02, false) >= 2, "higher loss keeps >= 2 parity shards");
        assert!(parity_for(60, 0.01, true) > parity_for(60, 0.01, false));
        // Huge keyframes are striped; every stripe gets protection and stays within GF(256).
        let p = parity_for(520, 0.05, true);
        assert!(
            compute_stripes(520, p)
                .iter()
                .all(|s| s.parity_count >= 2 && s.data_count + s.parity_count <= 255)
        );
        assert_eq!(parity_for(40, f32::NAN, false), 0);
        assert_eq!(parity_for(40, f32::NEG_INFINITY, true), 0);
    }

    #[test]
    fn decode_rejects_bogus_len_and_preserves_shards_on_error() {
        let mut fec = FecCodecCache::new();
        let mut one = vec![Some(vec![1u8; 10])];
        assert!(fec.decode_frame(1, 0, u32::MAX as usize, &mut one).is_err());
        assert!(fec.decode_frame(1, 0, 50, &mut one).is_err());

        // Mismatched shard size triggers Reed-Solomon error; existing shards must not be wiped.
        let mut bad = vec![Some(vec![1u8; 10]), None, Some(vec![2u8; 8])];
        assert!(fec.decode_frame(2, 1, 20, &mut bad).is_err());
        assert_eq!(bad[0].as_deref(), Some(&[1u8; 10][..]));
        assert_eq!(bad[2].as_deref(), Some(&[2u8; 8][..]));
    }
}
