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
        if frame.is_empty() {
            bail!("cannot FEC-encode empty frame");
        }
        let data_shards = frame.len().div_ceil(MAX_SHARD_PAYLOAD);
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

        let mut data_vecs: Vec<Vec<u8>> = Vec::with_capacity(total_shards);
        for i in 0..data_shards {
            let start = i * shard_size;
            let end = ((i + 1) * shard_size).min(frame.len());
            let mut s = vec![0u8; shard_size];
            if start < frame.len() {
                s[..(end - start)].copy_from_slice(&frame[start..end]);
            }
            data_vecs.push(s);
        }

        if parity_shards == 0 {
            return Ok((data_shards as u16, 0, data_vecs));
        }

        let stripes = compute_stripes(data_shards, parity_shards);
        if stripes
            .iter()
            .any(|st| st.data_count == 0 || st.data_count + st.parity_count > 255)
        {
            bail!("invalid FEC stripe layout for ({data_shards}, {parity_shards})");
        }

        // Zero-clone fast path for 99.9% of frames (single Reed-Solomon block <= 182 KB):
        // encodes parity shards completely IN-PLACE without cloning any data shards!
        if stripes.len() == 1 {
            for _ in 0..parity_shards {
                data_vecs.push(vec![0u8; shard_size]);
            }
            let rs = self.get(data_shards, parity_shards)?;
            rs.encode(&mut data_vecs)
                .map_err(|e| anyhow::anyhow!("FEC encode failed: {e}"))?;
            return Ok((data_shards as u16, parity_shards as u16, data_vecs));
        }

        let mut parity_vecs: Vec<Vec<u8>> = Vec::with_capacity(parity_shards);
        for st in stripes {
            if st.parity_count == 0 {
                continue;
            }
            let mut block: Vec<Vec<u8>> = Vec::with_capacity(st.data_count + st.parity_count);
            for shard in &data_vecs[st.data_offset..st.data_offset + st.data_count] {
                block.push(shard.clone());
            }
            for _ in 0..st.parity_count {
                block.push(vec![0u8; shard_size]);
            }
            let rs = self.get(st.data_count, st.parity_count)?;
            rs.encode(&mut block)
                .map_err(|e| anyhow::anyhow!("FEC encode failed: {e}"))?;
            parity_vecs.extend(block.into_iter().skip(st.data_count));
        }

        data_vecs.extend(parity_vecs);
        Ok((data_shards as u16, parity_shards as u16, data_vecs))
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
