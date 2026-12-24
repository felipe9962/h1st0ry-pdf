//! RFC 7932 Brotli stream decoder.

use crate::Decoded;
use crate::bitreader::BitReader;
use crate::huffman::{LitArena, SymArena, TreeMeta};
use crate::tables::{
    BLOCK_COUNT_BASE, BLOCK_COUNT_EXTRA, CONTEXT_LUT, DICT, DIST_SHORT_DELTA, DIST_SHORT_IDX,
    DOFFSET, IAC_TABLE, NDBITS, apply_transform,
};

/// Upper bound on commands that consume 0 input bits and produce 0 output bytes.
const MAX_ZERO_PROGRESS_CMDS: u32 = 1024;

type MetaArena = SymArena<8>;
type IacArena = SymArena<9>;
type DistArena = SymArena<8>;

/// Block-switching state for one of the three symbol categories (literals, IaC, distances).
struct BlockCat {
    nbltypes: usize,
    btype: usize,
    prev_btype: usize,
    blen: u32,
    btype_tree: TreeMeta,
    blen_tree: TreeMeta,
}

impl BlockCat {
    fn read(br: &mut BitReader<'_>, meta_arena: &mut MetaArena) -> Result<Self, ()> {
        let nbltypes = br.read_var_u8()?;
        if nbltypes >= 2 {
            let btype_tree = meta_arena.read_tree(br, nbltypes + 2)?;
            let blen_tree = meta_arena.read_tree(br, 26)?;
            let blen = read_block_count(br, meta_arena, blen_tree)?;
            Ok(Self {
                nbltypes,
                btype: 0,
                prev_btype: 1,
                blen,
                btype_tree,
                blen_tree,
            })
        } else {
            Ok(Self {
                nbltypes: 1,
                btype: 0,
                prev_btype: 1,
                blen: 1 << 24,
                btype_tree: TreeMeta::default(),
                blen_tree: TreeMeta::default(),
            })
        }
    }

    #[cold]
    #[inline(never)]
    fn switch(&mut self, br: &mut BitReader<'_>, meta_arena: &MetaArena) -> Result<(), ()> {
        if self.nbltypes <= 1 {
            return Err(());
        }
        let sym = meta_arena.decode(br, self.btype_tree)? as usize;
        let next = if sym == 0 {
            self.prev_btype
        } else if sym == 1 {
            let t = self.btype + 1;
            if t == self.nbltypes { 0 } else { t }
        } else {
            sym - 2
        };
        self.prev_btype = self.btype;
        self.btype = next;
        self.blen = read_block_count(br, meta_arena, self.blen_tree)?;
        Ok(())
    }
}

#[inline]
fn read_block_count(br: &mut BitReader<'_>, arena: &MetaArena, tree: TreeMeta) -> Result<u32, ()> {
    let code = arena.decode(br, tree)? as usize;
    let base = BLOCK_COUNT_BASE[code];
    let extra = BLOCK_COUNT_EXTRA[code] as u32;
    Ok(base + br.read_bits(extra)?)
}

fn inverse_move_to_front(v: &mut [u8]) {
    let mut mtf = [0u8; 256];
    for (i, slot) in mtf.iter_mut().enumerate() {
        *slot = i as u8;
    }
    for elem in v.iter_mut() {
        let idx = *elem as usize;
        let val = mtf[idx];
        *elem = val;
        mtf.copy_within(0..idx, 1);
        mtf[0] = val;
    }
}

fn read_context_map(
    br: &mut BitReader<'_>,
    cmap_arena: &mut MetaArena,
    ntrees: usize,
    map_size: usize,
    cmap: &mut Vec<u8>,
) -> Result<(), ()> {
    cmap.clear();
    cmap.resize(map_size, 0);
    if ntrees < 2 {
        return Ok(());
    }
    let rlemax = br.read_rlemax()?;
    cmap_arena.clear();
    let tree = cmap_arena.read_tree(br, ntrees + rlemax)?;
    let mut i = 0usize;
    while i < map_size {
        let code = cmap_arena.decode(br, tree)? as usize;
        if code == 0 {
            i += 1;
        } else if code <= rlemax {
            let run = (1usize << code) + br.read_bits(code as u32)? as usize;
            if i + run > map_size {
                return Err(());
            }
            i += run;
        } else {
            cmap[i] = (code - rlemax) as u8;
            i += 1;
        }
    }
    if br.read_bit()? == 1 {
        inverse_move_to_front(cmap);
    }
    Ok(())
}

/// Ensures `out.len() - wp >= need` (capped at `max`), growing geometrically in chunks.
#[inline(always)]
fn ensure_room(out: &mut Vec<u8>, wp: usize, need: usize, max: usize) {
    if out.len() - wp < need {
        grow_room(out, wp, need, max);
    }
}

#[cold]
#[inline(never)]
fn grow_room(out: &mut Vec<u8>, wp: usize, need: usize, max: usize) {
    let target = wp.saturating_add(need).min(max);
    if target > out.len() {
        let doubled = out.len().saturating_mul(2).max(256);
        let new_len = doubled.max(target).min(max);
        out.resize(new_len, 0);
    }
}

/// Copies `len` bytes from `out[wp - distance..]` to `out[wp..]`, using fixed-width inline
/// copies on the common short-match path so LLVM emits plain loads/stores instead of `memcpy`.
#[inline(always)]
fn copy_in_buf(out: &mut [u8], wp: usize, distance: usize, len: usize) {
    debug_assert!(distance >= 1 && distance <= wp && wp + len <= out.len());
    if len == 0 {
        return;
    }
    let src = wp - distance;
    if distance >= 8 && len <= 24 && out.len() - wp >= 24 {
        out.copy_within(src..src + 8, wp);
        if len > 8 {
            out.copy_within(src + 8..src + 16, wp + 8);
            if len > 16 {
                out.copy_within(src + 16..src + 24, wp + 16);
            }
        }
        return;
    }
    if distance >= len {
        out.copy_within(src..src + len, wp);
    } else if distance == 1 {
        let b = out[wp - 1];
        out[wp..wp + len].fill(b);
    } else {
        copy_overlapping(out, wp, distance, len);
    }
}

#[cold]
#[inline(never)]
fn copy_overlapping(out: &mut [u8], mut wp: usize, distance: usize, mut rem: usize) {
    let start = wp - distance;
    let mut avail = distance;
    while rem > 0 {
        let step = rem.min(avail);
        out.copy_within(start..start + step, wp);
        wp += step;
        rem -= step;
        avail += step;
    }
}

#[inline(always)]
fn tail_bytes(out: &[u8], wp: usize) -> (u8, u8) {
    if wp >= 2 {
        (out[wp - 1], out[wp - 2])
    } else if wp == 1 {
        (out[0], 0)
    } else {
        (0, 0)
    }
}

#[inline]
fn load_lit_row(cmap_l: &[u8], btype: usize, lit_trees: &[u32], dst: &mut [u32; 64]) {
    let row = &cmap_l[btype * 64..btype * 64 + 64];
    for i in 0..64 {
        dst[i] = lit_trees[row[i] as usize];
    }
}

#[inline]
fn load_dist_row(cmap_d: &[u8], btype: usize, dist_trees: &[TreeMeta], dst: &mut [TreeMeta; 4]) {
    let row = &cmap_d[btype * 4..btype * 4 + 4];
    for i in 0..4 {
        dst[i] = dist_trees[row[i] as usize];
    }
}

/// Core Brotli decoder implementation with an optional raw LZ77 prefix dictionary.
pub fn decode_stream(data: &[u8], prefix: &[u8], max: usize) -> Decoded {
    // Never reserve more than 4x input (and at most 1 MiB) before bytes are produced.
    let init_cap = data.len().saturating_mul(4).min(max).min(1 << 20);
    let mut out = Vec::with_capacity(init_cap);
    let mut wp = 0usize;

    let ok = decode_inner(data, prefix, max, &mut out, &mut wp).is_ok();
    out.truncate(wp);
    Decoded {
        bytes: out,
        complete: ok,
    }
}

fn decode_inner(
    data: &[u8],
    prefix: &[u8],
    max: usize,
    out: &mut Vec<u8>,
    wp_out: &mut usize,
) -> Result<(), ()> {
    let mut br = BitReader::new(data);
    let wbits = br.read_wbits()?;
    let window_size = (1usize << wbits) - 16;

    let mut dist_rb: [usize; 4] = [16, 15, 11, 4];
    let mut dist_rb_idx = 0usize;
    let mut p1 = 0u8;
    let mut p2 = 0u8;
    let mut wp = 0usize;
    let mut zero_progress_cmds = 0u32;
    let mut last_zero_bit_pos = usize::MAX;

    let mut meta_arena = MetaArena::new();
    let mut cmap_arena = MetaArena::new();
    let mut lit_arena = LitArena::new();
    let mut iac_arena = IacArena::new();
    let mut dist_arena = DistArena::new();

    let mut cmode: Vec<u8> = Vec::new();
    let mut cmap_l: Vec<u8> = Vec::new();
    let mut cmap_d: Vec<u8> = Vec::new();
    let mut lit_trees: Vec<u32> = Vec::new();
    let mut iac_trees: Vec<TreeMeta> = Vec::new();
    let mut dist_trees: Vec<TreeMeta> = Vec::new();

    let mut cur_lit_offsets = [0u32; 64];
    let mut cur_dist_trees = [TreeMeta::default(); 4];

    macro_rules! fail {
        () => {{
            *wp_out = wp;
            return Err(());
        }};
    }
    macro_rules! try_fail {
        ($e:expr) => {
            match $e {
                Ok(v) => v,
                Err(()) => fail!(),
            }
        };
    }

    loop {
        let is_last = try_fail!(br.read_bit()) == 1;
        if is_last && try_fail!(br.read_bit()) == 1 {
            try_fail!(br.align_to_byte());
            *wp_out = wp;
            return Ok(());
        }

        let mnibbles_code = try_fail!(br.read_bits(2));
        if mnibbles_code == 3 {
            // Empty / metadata meta-block (RFC 7932 §9.2).
            if try_fail!(br.read_bit()) != 0 {
                fail!();
            }
            let mskipbytes = try_fail!(br.read_bits(2));
            let mskiplen = if mskipbytes == 0 {
                0usize
            } else {
                let raw = try_fail!(br.read_bits(mskipbytes * 8));
                if mskipbytes > 1 && (raw >> ((mskipbytes - 1) * 8)) == 0 {
                    fail!();
                }
                raw as usize + 1
            };
            try_fail!(br.align_to_byte());
            try_fail!(br.skip_aligned_bytes(mskiplen));
            if is_last {
                *wp_out = wp;
                return Ok(());
            }
            continue;
        }

        let mnibbles = mnibbles_code + 4;
        let mlen_raw = try_fail!(br.read_bits(mnibbles * 4));
        if mnibbles > 4 && (mlen_raw >> ((mnibbles - 1) * 4)) == 0 {
            fail!();
        }
        let mlen = mlen_raw as usize + 1;

        if !is_last && try_fail!(br.read_bit()) == 1 {
            // Uncompressed meta-block: append directly without zero-filling when `wp == out.len()`.
            try_fail!(br.align_to_byte());
            let room = max - wp;
            if room == 0 {
                fail!();
            }
            let want = mlen.min(room);
            let (slice, got_all_want) = br.take_aligned_bytes(want);
            if !slice.is_empty() {
                if wp == out.len() {
                    out.extend_from_slice(slice);
                    wp = out.len();
                } else {
                    ensure_room(out, wp, slice.len(), max);
                    out[wp..wp + slice.len()].copy_from_slice(slice);
                    wp += slice.len();
                }
            }
            if !got_all_want || mlen > room {
                fail!();
            }
            (p1, p2) = tail_bytes(out, wp);
            continue;
        }

        if wp >= max {
            fail!();
        }

        // Parse meta-block header (RFC 7932 §9.2).
        meta_arena.clear();
        let mut cat_l = try_fail!(BlockCat::read(&mut br, &mut meta_arena));
        let mut cat_i = try_fail!(BlockCat::read(&mut br, &mut meta_arena));
        let mut cat_d = try_fail!(BlockCat::read(&mut br, &mut meta_arena));

        let npostfix = try_fail!(br.read_bits(2)) as usize;
        let ndirect = (try_fail!(br.read_bits(4)) as usize) << npostfix;
        let postfix_mask = (1usize << npostfix) - 1;
        let dist_alphabet_size = 16 + ndirect + (48usize << npostfix);

        cmode.clear();
        for _ in 0..cat_l.nbltypes {
            cmode.push(try_fail!(br.read_bits(2)) as u8);
        }

        let ntrees_l = try_fail!(br.read_var_u8());
        try_fail!(read_context_map(
            &mut br,
            &mut cmap_arena,
            ntrees_l,
            64 * cat_l.nbltypes,
            &mut cmap_l,
        ));

        let ntrees_d = try_fail!(br.read_var_u8());
        try_fail!(read_context_map(
            &mut br,
            &mut cmap_arena,
            ntrees_d,
            4 * cat_d.nbltypes,
            &mut cmap_d,
        ));

        lit_arena.clear();
        lit_trees.clear();
        for _ in 0..ntrees_l {
            lit_trees.push(try_fail!(lit_arena.read_tree(&mut br)));
        }

        iac_arena.clear();
        iac_trees.clear();
        for _ in 0..cat_i.nbltypes {
            iac_trees.push(try_fail!(iac_arena.read_tree(&mut br, 704)));
        }

        dist_arena.clear();
        dist_trees.clear();
        for _ in 0..ntrees_d {
            dist_trees.push(try_fail!(dist_arena.read_tree(&mut br, dist_alphabet_size)));
        }

        // Materialize the initial working slice once up to the already-reserved capacity.
        if out.is_empty() {
            let initial_work = out.capacity().min(max);
            out.resize(initial_work, 0);
        }

        let mut cur_cmode = cmode[0] as usize;
        let mut lit_lut1 = &CONTEXT_LUT[cur_cmode][0];
        let mut lit_lut2 = &CONTEXT_LUT[cur_cmode][1];
        if ntrees_l > 1 {
            load_lit_row(&cmap_l, 0, &lit_trees, &mut cur_lit_offsets);
        }
        let mut cur_iac_tree = iac_trees[0];
        load_dist_row(&cmap_d, 0, &dist_trees, &mut cur_dist_trees);

        let mut remaining_mb = mlen;

        // Main command loop for this compressed meta-block.
        while remaining_mb > 0 {
            if cat_i.blen == 0 {
                try_fail!(cat_i.switch(&mut br, &meta_arena));
                cur_iac_tree = iac_trees[cat_i.btype];
            }
            cat_i.blen -= 1;

            if br.nbits < 32 {
                br.refill();
            }
            let iac = if br.nbits >= 15 {
                iac_arena.decode_fast(&mut br, cur_iac_tree) as usize
            } else {
                try_fail!(iac_arena.decode(&mut br, cur_iac_tree)) as usize
            };
            let entry = IAC_TABLE[iac];
            let iex = entry.insert_extra as u32;
            let cex = entry.copy_extra as u32;
            let (ilen, clen) = if br.nbits >= iex + cex {
                let il = entry.insert_base as usize + br.read_bits_avail(iex) as usize;
                let cl = entry.copy_base as usize + br.read_bits_avail(cex) as usize;
                (il, cl)
            } else {
                let il = entry.insert_base as usize + try_fail!(br.read_bits(iex)) as usize;
                let cl = entry.copy_base as usize + try_fail!(br.read_bits(cex)) as usize;
                (il, cl)
            };

            if ilen > 0 {
                if ilen > remaining_mb {
                    fail!();
                }
                let room = max - wp;
                let to_emit = ilen.min(room);
                let mut left = to_emit;

                if ntrees_l == 1 {
                    let single_off = lit_trees[0];
                    while left > 0 {
                        if cat_l.blen == 0 {
                            try_fail!(cat_l.switch(&mut br, &meta_arena));
                        }
                        let step = left.min(cat_l.blen as usize);
                        let mut rem = step;
                        while rem > 0 {
                            let chunk = rem.min(4096);
                            ensure_room(out, wp, chunk, max);
                            let dst = &mut out[wp..wp + chunk];
                            let mut k = 0usize;
                            while k + 3 <= chunk {
                                if br.nbits < 45 {
                                    br.refill();
                                    if br.nbits < 45 {
                                        break;
                                    }
                                }
                                dst[k] = lit_arena.decode_fast(&mut br, single_off);
                                dst[k + 1] = lit_arena.decode_fast(&mut br, single_off);
                                dst[k + 2] = lit_arena.decode_fast(&mut br, single_off);
                                k += 3;
                            }
                            while k < chunk {
                                if br.nbits < 15 {
                                    br.refill();
                                }
                                if br.nbits >= 15 {
                                    dst[k] = lit_arena.decode_fast(&mut br, single_off);
                                    k += 1;
                                } else {
                                    match lit_arena.decode(&mut br, single_off) {
                                        Ok(b) => {
                                            dst[k] = b;
                                            k += 1;
                                        }
                                        Err(()) => {
                                            *wp_out = wp + k;
                                            return Err(());
                                        }
                                    }
                                }
                            }
                            wp += chunk;
                            rem -= chunk;
                        }
                        cat_l.blen -= step as u32;
                        left -= step;
                    }
                } else {
                    while left > 0 {
                        if cat_l.blen == 0 {
                            try_fail!(cat_l.switch(&mut br, &meta_arena));
                            cur_cmode = cmode[cat_l.btype] as usize;
                            lit_lut1 = &CONTEXT_LUT[cur_cmode][0];
                            lit_lut2 = &CONTEXT_LUT[cur_cmode][1];
                            load_lit_row(&cmap_l, cat_l.btype, &lit_trees, &mut cur_lit_offsets);
                        }
                        let step = left.min(cat_l.blen as usize);
                        let mut rem = step;
                        while rem > 0 {
                            let chunk = rem.min(4096);
                            ensure_room(out, wp, chunk, max);
                            let dst = &mut out[wp..wp + chunk];
                            let mut k = 0usize;
                            while k + 3 <= chunk {
                                if br.nbits < 45 {
                                    br.refill();
                                    if br.nbits < 45 {
                                        break;
                                    }
                                }
                                let cid0 = (lit_lut1[p1 as usize] | lit_lut2[p2 as usize]) as usize;
                                let b0 = lit_arena.decode_fast(&mut br, cur_lit_offsets[cid0 & 63]);
                                dst[k] = b0;
                                p2 = p1;
                                p1 = b0;

                                let cid1 = (lit_lut1[p1 as usize] | lit_lut2[p2 as usize]) as usize;
                                let b1 = lit_arena.decode_fast(&mut br, cur_lit_offsets[cid1 & 63]);
                                dst[k + 1] = b1;
                                p2 = p1;
                                p1 = b1;

                                let cid2 = (lit_lut1[p1 as usize] | lit_lut2[p2 as usize]) as usize;
                                let b2 = lit_arena.decode_fast(&mut br, cur_lit_offsets[cid2 & 63]);
                                dst[k + 2] = b2;
                                p2 = p1;
                                p1 = b2;

                                k += 3;
                            }
                            while k < chunk {
                                if br.nbits < 15 {
                                    br.refill();
                                }
                                let cid = (lit_lut1[p1 as usize] | lit_lut2[p2 as usize]) as usize;
                                if br.nbits >= 15 {
                                    let b =
                                        lit_arena.decode_fast(&mut br, cur_lit_offsets[cid & 63]);
                                    dst[k] = b;
                                    p2 = p1;
                                    p1 = b;
                                    k += 1;
                                } else {
                                    match lit_arena.decode(&mut br, cur_lit_offsets[cid & 63]) {
                                        Ok(b) => {
                                            dst[k] = b;
                                            p2 = p1;
                                            p1 = b;
                                            k += 1;
                                        }
                                        Err(()) => {
                                            *wp_out = wp + k;
                                            return Err(());
                                        }
                                    }
                                }
                            }
                            wp += chunk;
                            rem -= chunk;
                        }
                        cat_l.blen -= step as u32;
                        left -= step;
                    }
                }

                if to_emit < ilen {
                    fail!();
                }
                remaining_mb -= ilen;
                if remaining_mb == 0 {
                    break;
                }
            }

            // Decode backward distance.
            let (dcode, distance) = if iac < 128 {
                (0usize, dist_rb[(dist_rb_idx + 3) & 3])
            } else {
                if cat_d.blen == 0 {
                    try_fail!(cat_d.switch(&mut br, &meta_arena));
                    load_dist_row(&cmap_d, cat_d.btype, &dist_trees, &mut cur_dist_trees);
                }
                cat_d.blen -= 1;

                if br.nbits < 39 {
                    br.refill();
                }
                let dcid = (clen - 2).min(3);
                let dcode = if br.nbits >= 15 {
                    dist_arena.decode_fast(&mut br, cur_dist_trees[dcid]) as usize
                } else {
                    try_fail!(dist_arena.decode(&mut br, cur_dist_trees[dcid])) as usize
                };

                let dist = if dcode < 16 {
                    let base = dist_rb[(dist_rb_idx + DIST_SHORT_IDX[dcode]) & 3] as i64;
                    let d = base + DIST_SHORT_DELTA[dcode] as i64;
                    if d <= 0 {
                        fail!();
                    }
                    d as usize
                } else if dcode < 16 + ndirect {
                    dcode - 15
                } else {
                    let adj = dcode - ndirect - 16;
                    let ndistbits = (1 + (adj >> (npostfix + 1))) as u32;
                    let dextra = if br.nbits >= ndistbits {
                        br.read_bits_avail(ndistbits) as usize
                    } else {
                        try_fail!(br.read_bits(ndistbits)) as usize
                    };
                    let hcode = adj >> npostfix;
                    let lcode = adj & postfix_mask;
                    let offset = ((2 + (hcode & 1)) << ndistbits) - 4;
                    ((offset + dextra) << npostfix) + lcode + ndirect + 1
                };
                (dcode, dist)
            };

            let max_backward = wp.min(window_size);
            let max_lz77 = max_backward.saturating_add(prefix.len());

            if distance <= max_lz77 {
                if dcode != 0 {
                    dist_rb[dist_rb_idx] = distance;
                    dist_rb_idx = (dist_rb_idx + 1) & 3;
                }
                if clen > remaining_mb {
                    fail!();
                }
                let room = max - wp;
                let to_copy = clen.min(room);
                ensure_room(out, wp, to_copy, max);

                if distance <= max_backward {
                    copy_in_buf(out, wp, distance, to_copy);
                    wp += to_copy;
                } else {
                    let dist_in_prefix = distance - max_backward;
                    let dict_addr = prefix.len() - dist_in_prefix;
                    let from_prefix = dist_in_prefix.min(to_copy);
                    out[wp..wp + from_prefix]
                        .copy_from_slice(&prefix[dict_addr..dict_addr + from_prefix]);
                    wp += from_prefix;
                    let rem = to_copy - from_prefix;
                    if rem > 0 {
                        copy_in_buf(out, wp, distance, rem);
                        wp += rem;
                    }
                }

                if to_copy < clen {
                    fail!();
                }
                remaining_mb -= clen;
                if ntrees_l > 1 {
                    (p1, p2) = tail_bytes(out, wp);
                }
            } else {
                // Static dictionary reference (RFC 7932 §8). Not pushed to distance ring buffer.
                if !(4..=24).contains(&clen) {
                    fail!();
                }
                let word_id = distance - (max_lz77 + 1);
                let ndbits = NDBITS[clen] as u32;
                let index = word_id & ((1usize << ndbits) - 1);
                let transform_id = word_id >> ndbits;
                if transform_id > 120 {
                    fail!();
                }
                let wstart = DOFFSET[clen] + index * clen;
                let base_word = &DICT[wstart..wstart + clen];

                ensure_room(out, wp, 38, max);
                let tlen = if out.len() - wp >= 38 {
                    let tlen = apply_transform(base_word, transform_id, &mut out[wp..wp + 38]);
                    if tlen > remaining_mb {
                        fail!();
                    }
                    wp += tlen;
                    tlen
                } else {
                    let mut wbuf = [0u8; 38];
                    let tlen = apply_transform(base_word, transform_id, &mut wbuf);
                    if tlen > remaining_mb {
                        fail!();
                    }
                    let room = max - wp;
                    let to_copy = tlen.min(room);
                    out[wp..wp + to_copy].copy_from_slice(&wbuf[..to_copy]);
                    wp += to_copy;
                    if to_copy < tlen {
                        fail!();
                    }
                    tlen
                };

                if tlen > 0 {
                    remaining_mb -= tlen;
                    if ntrees_l > 1 {
                        (p1, p2) = tail_bytes(out, wp);
                    }
                } else if ilen == 0 {
                    let bp = br.bit_pos();
                    if bp == last_zero_bit_pos {
                        zero_progress_cmds += 1;
                        if zero_progress_cmds > MAX_ZERO_PROGRESS_CMDS {
                            fail!();
                        }
                    } else {
                        last_zero_bit_pos = bp;
                    }
                }
            }
        }

        if ntrees_l == 1 {
            (p1, p2) = tail_bytes(out, wp);
        }

        if is_last {
            try_fail!(br.align_to_byte());
            *wp_out = wp;
            return Ok(());
        }
    }
}
