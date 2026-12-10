use crate::MAX_SHARD_PAYLOAD;
use anyhow::{Result, bail};
use reed_solomon_erasure::galois_8::ReedSolomon;
use std::collections::HashMap;

/// GF(256) supports at most 255 total shards per Reed-Solomon block.
/// Using max 160 data shards per stripe leaves ample room for up to 35%+ parity (<= 220 total shards/block)
/// while guaranteeing `shard_size` NEVER exceeds `MAX_SHARD_PAYLOAD` (1140 bytes — zero IP/Tailscale fragmentation!).
const MAX_BLOCK_DATA_SHARDS: usize = 160;
const MAX_BLOCK_TOTAL_SHARDS: usize = 250;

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
    let num_blocks = if data_shards <= MAX_BLOCK_DATA_SHARDS
        && data_shards + parity_shards <= MAX_BLOCK_TOTAL_SHARDS
    {
        1
    } else {
        let by_data = data_shards.div_ceil(MAX_BLOCK_DATA_SHARDS);
        let by_total = (data_shards + parity_shards).div_ceil(MAX_BLOCK_TOTAL_SHARDS);
        by_data.max(by_total)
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
    if data_shards == 0 || shards.len() != data_shards + parity_shards {
        return false;
    }
    if data_shards <= MAX_BLOCK_DATA_SHARDS && data_shards + parity_shards <= MAX_BLOCK_TOTAL_SHARDS
    {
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

/// Returns the missing data shard indices needed to complete any incomplete FEC stripes.
pub fn missing_data_shards_for_nack(
    data_shards: usize,
    parity_shards: usize,
    shards: &[Option<Vec<u8>>],
    scan_limit: usize,
    max_nacks: usize,
) -> Vec<u16> {
    let mut missing = Vec::new();
    if data_shards == 0 || shards.len() != data_shards + parity_shards {
        return missing;
    }
    for st in compute_stripes(data_shards, parity_shards) {
        let d_slice = &shards[st.data_offset..st.data_offset + st.data_count];
        let p_slice = &shards[st.parity_offset..st.parity_offset + st.parity_count];
        let present = d_slice.iter().filter(|s| s.is_some()).count()
            + p_slice.iter().filter(|s| s.is_some()).count();
        let still_needed = st.data_count.saturating_sub(present);
        if still_needed == 0 {
            continue;
        }
        let mut stripe_added = 0usize;
        for local_i in 0..st.data_count {
            let global_i = st.data_offset + local_i;
            if global_i >= scan_limit {
                break;
            }
            if shards[global_i].is_none() {
                missing.push(global_i as u16);
                stripe_added += 1;
                if missing.len() >= max_nacks || stripe_added >= still_needed + 2 {
                    break;
                }
            }
        }
        if missing.len() >= max_nacks {
            break;
        }
    }
    missing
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
        let key = (data, parity);
        if !self.cache.contains_key(&key) {
            let rs = ReedSolomon::new(data, parity)
                .map_err(|e| anyhow::anyhow!("ReedSolomon({data}, {parity}) init failed: {e}"))?;
            self.cache.insert(key, rs);
        }
        Ok(self.cache.get(&key).unwrap())
    }

    /// Splits a video frame into MTU-safe (`<= 1140B`) data shards + Reed-Solomon parity shards.
    /// Automatically uses multi-block striping for huge keyframes (>180 KB) so UDP packets NEVER fragment!
    pub fn encode_frame(&mut self, frame: &[u8], fec_ratio: f32) -> Result<(u16, u16, Vec<Vec<u8>>)> {
        if frame.is_empty() {
            bail!("cannot FEC-encode empty frame");
        }

        let shard_size = MAX_SHARD_PAYLOAD;
        let data_shards = frame.len().div_ceil(shard_size);
        if data_shards > 4096 {
            bail!("frame too large ({} bytes)", frame.len());
        }

        let clamped_ratio = fec_ratio.clamp(0.0, 0.45);
        let parity_shards = if clamped_ratio > 0.001 {
            let num_blocks = data_shards.div_ceil(MAX_BLOCK_DATA_SHARDS);
            let raw = ((data_shards as f32) * clamped_ratio).ceil() as usize;
            // On Wi-Fi (fec_ratio > 0), protect EVERY stripe (including small 1-3 shard P-frames)
            // with at least 2 parity shards per block so 2-packet Wi-Fi bursts heal silently with 0ms lag!
            let min_p = 2 * num_blocks;
            let max_p = num_blocks * (MAX_BLOCK_TOTAL_SHARDS - MAX_BLOCK_DATA_SHARDS);
            raw.clamp(min_p, max_p)
        } else {
            0
        };

        let mut data_vecs: Vec<Vec<u8>> = Vec::with_capacity(data_shards + parity_shards);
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
            for i in st.data_offset..st.data_offset + st.data_count {
                block.push(data_vecs[i].clone());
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
        if shards.len() != data_shards + parity_shards {
            bail!(
                "shard slot mismatch: got {}, expected {}",
                shards.len(),
                data_shards + parity_shards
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
                let d_all = shards[st.data_offset..st.data_offset + st.data_count]
                    .iter()
                    .all(|s| s.is_some());
                if d_all {
                    continue;
                }
                if st.parity_count == 0 {
                    bail!("missing data shard in stripe with no parity");
                }
                let mut block: Vec<Option<Vec<u8>>> =
                    Vec::with_capacity(st.data_count + st.parity_count);
                for i in st.data_offset..st.data_offset + st.data_count {
                    block.push(shards[i].take());
                }
                for i in st.parity_offset..st.parity_offset + st.parity_count {
                    block.push(shards[i].take());
                }
                let present = block.iter().filter(|s| s.is_some()).count();
                if present < st.data_count {
                    bail!("not enough shards in stripe ({present}/{})", st.data_count);
                }
                let rs = self.get(st.data_count, st.parity_count)?;
                rs.reconstruct_data(&mut block)
                    .map_err(|e| anyhow::anyhow!("FEC reconstruct failed: {e}"))?;
                for (local_i, slot) in block.into_iter().take(st.data_count).enumerate() {
                    shards[st.data_offset + local_i] = slot;
                }
                recovered = true;
            }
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
        let (k, p, shards) = fec.encode_frame(&original, 0.25).unwrap();
        assert!(p >= 3);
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
        let (k, p, shards) = fec.encode_frame(&original, 0.15).unwrap();
        assert!(k > 500);
        assert!(p >= 60);
        // CRITICAL: Every single shard MUST stay <= 1140 bytes (zero Ethernet/IPv6/Tailscale fragmentation!)
        assert!(shards.iter().all(|s| s.len() == MAX_SHARD_PAYLOAD));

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
        let (k, p, shards) = fec.encode_frame(&original, 0.0).unwrap();
        assert_eq!(p, 0);
        let mut slots: Vec<Option<Vec<u8>>> = shards.into_iter().map(Some).collect();
        let (decoded, was_recovered) = fec
            .decode_frame(k as usize, p as usize, original.len(), &mut slots)
            .unwrap();
        assert!(!was_recovered);
        assert_eq!(decoded, original);
    }
}
