//! SP-GiST radix prefix trie (`text_ops`), split from `spgist_tree.rs`.
use pgarbor_common::{KvRead, KvWrite, Oid, PgError, Result, SqlState};

use super::{decode_meta, encode_meta, SpGistStats, META_VERSION};

const RADIX_BUCKET_CAP: usize = 16;

fn radix_meta_key(index_oid: Oid, col: u8) -> [u8; 8] {
    let oid = index_oid.to_be_bytes();
    [oid[0], oid[1], oid[2], oid[3], col, b'S', b'R', b'M']
}

fn radix_node_key(index_oid: Oid, col: u8, node_id: u64) -> [u8; 16] {
    let oid = index_oid.to_be_bytes();
    let nid = node_id.to_be_bytes();
    [
        oid[0], oid[1], oid[2], oid[3], col, b'S', b'R', b'N',
        nid[0], nid[1], nid[2], nid[3], nid[4], nid[5], nid[6], nid[7],
    ]
}

#[derive(Clone, Debug)]
enum RadixNode {
    Leaf { entries: Vec<(Vec<u8>, u64)> },
    Inner { prefix: Vec<u8>, exact: Vec<u64>, edges: Vec<(u8, u64)> },
}

impl RadixNode {
    fn encode(&self) -> Result<Vec<u8>> {
        let len_u32 = |n: usize, what: &str| {
            u32::try_from(n).map_err(|_| {
                PgError::new(
                    SqlState::PROGRAM_LIMIT_EXCEEDED,
                    format!("SP-GiST radix {what} length exceeds u32 limit"),
                )
            })
        };
        let mut out = Vec::new();
        out.push(META_VERSION);
        match self {
            RadixNode::Leaf { entries } => {
                out.push(0);
                out.extend_from_slice(&len_u32(entries.len(), "leaf entry count")?.to_le_bytes());
                for (k, rowid) in entries {
                    out.extend_from_slice(&len_u32(k.len(), "key")?.to_le_bytes());
                    out.extend_from_slice(k);
                    out.extend_from_slice(&rowid.to_le_bytes());
                }
            }
            RadixNode::Inner { prefix, exact, edges } => {
                out.push(1);
                out.extend_from_slice(&len_u32(prefix.len(), "prefix")?.to_le_bytes());
                out.extend_from_slice(prefix);
                out.extend_from_slice(&len_u32(exact.len(), "exact list")?.to_le_bytes());
                for &r in exact {
                    out.extend_from_slice(&r.to_le_bytes());
                }
                out.extend_from_slice(&len_u32(edges.len(), "edge list")?.to_le_bytes());
                for &(b, c) in edges {
                    out.push(b);
                    out.extend_from_slice(&c.to_le_bytes());
                }
            }
        }
        Ok(out)
    }

    fn decode(bytes: &[u8]) -> Result<RadixNode> {
        let corrupt = || PgError::corruption("invalid SP-GiST radix node");
        if bytes.len() < 6 || bytes[0] != META_VERSION {
            return Err(corrupt());
        }
        let u32_at = |o: usize| -> Result<u32> {
            let s: [u8; 4] = bytes.get(o..o + 4).and_then(|b| b.try_into().ok()).ok_or_else(corrupt)?;
            Ok(u32::from_le_bytes(s))
        };
        let u64_at = |o: usize| -> Result<u64> {
            let s: [u8; 8] = bytes.get(o..o + 8).and_then(|b| b.try_into().ok()).ok_or_else(corrupt)?;
            Ok(u64::from_le_bytes(s))
        };
        match bytes[1] {
            0 => {
                let count = u32_at(2)? as usize;
                let mut off = 6;
                let mut entries = Vec::with_capacity(count);
                for _ in 0..count {
                    let len = u32_at(off)? as usize;
                    off += 4;
                    let key = bytes.get(off..off + len).ok_or_else(corrupt)?.to_vec();
                    off += len;
                    let rowid = u64_at(off)?;
                    off += 8;
                    entries.push((key, rowid));
                }
                if off != bytes.len() {
                    return Err(corrupt());
                }
                Ok(RadixNode::Leaf { entries })
            }
            1 => {
                let plen = u32_at(2)? as usize;
                let mut off = 6;
                let prefix = bytes.get(off..off + plen).ok_or_else(corrupt)?.to_vec();
                off += plen;
                let elen = u32_at(off)? as usize;
                off += 4;
                let mut exact = Vec::with_capacity(elen);
                for _ in 0..elen {
                    exact.push(u64_at(off)?);
                    off += 8;
                }
                let n_edges = u32_at(off)? as usize;
                off += 4;
                let mut edges = Vec::with_capacity(n_edges);
                for _ in 0..n_edges {
                    let b = *bytes.get(off).ok_or_else(corrupt)?;
                    let c = u64_at(off + 1)?;
                    off += 9;
                    edges.push((b, c));
                }
                if off != bytes.len() {
                    return Err(corrupt());
                }
                Ok(RadixNode::Inner { prefix, exact, edges })
            }
            _ => Err(corrupt()),
        }
    }
}

fn common_prefix_len(entries: &[(Vec<u8>, u64)]) -> usize {
    let Some(first) = entries.first() else { return 0 };
    let mut len = first.0.len();
    for (k, _) in &entries[1..] {
        len = len.min(k.len());
        let mut i = 0;
        while i < len && k[i] == first.0[i] {
            i += 1;
        }
        len = i;
        if len == 0 {
            break;
        }
    }
    len
}

/// Bulk-build a compressed SP-GiST radix prefix trie from `(bytes, rowid)` entries.
pub fn radix_bulk_build(
    kv: &mut dyn KvWrite,
    index_oid: Oid,
    col: u8,
    entries: &[(Vec<u8>, u64)],
) -> Result<()> {
    if entries.is_empty() {
        return kv.put(&radix_meta_key(index_oid, col), &encode_meta(0, 1, 0));
    }
    let mut next_id = 1u64;
    let root = radix_build_rec(kv, index_oid, col, entries.to_vec(), &mut next_id, 0)?;
    kv.put(&radix_meta_key(index_oid, col), &encode_meta(root, next_id, entries.len() as u64))
}

fn radix_build_rec(
    kv: &mut dyn KvWrite,
    index_oid: Oid,
    col: u8,
    entries: Vec<(Vec<u8>, u64)>,
    next_id: &mut u64,
    depth: usize,
) -> Result<u64> {
    let id = *next_id;
    *next_id += 1;
    if entries.len() <= RADIX_BUCKET_CAP || depth >= 64 {
        kv.put(&radix_node_key(index_oid, col, id), &RadixNode::Leaf { entries }.encode()?)?;
        return Ok(id);
    }
    let lcp = common_prefix_len(&entries);
    let prefix = entries[0].0[..lcp].to_vec();
    let mut exact = Vec::new();
    let mut groups: std::collections::BTreeMap<u8, Vec<(Vec<u8>, u64)>> = std::collections::BTreeMap::new();
    for (k, r) in entries {
        if k.len() == lcp {
            exact.push(r);
        } else {
            let label = k[lcp];
            let suffix = k[lcp + 1..].to_vec();
            groups.entry(label).or_default().push((suffix, r));
        }
    }
    let mut edges = Vec::with_capacity(groups.len());
    for (label, sub) in groups {
        let child = radix_build_rec(kv, index_oid, col, sub, next_id, depth + 1)?;
        edges.push((label, child));
    }
    kv.put(&radix_node_key(index_oid, col, id), &RadixNode::Inner { prefix, exact, edges }.encode()?)?;
    Ok(id)
}

/// Pruned SP-GiST radix prefix search (`^@` / `LIKE 'prefix%'`).
pub fn radix_search_prefix(
    kv: &dyn KvRead,
    index_oid: Oid,
    col: u8,
    prefix: &[u8],
) -> Result<(Vec<u64>, SpGistStats)> {
    let mut stats = SpGistStats::default();
    let Some(bytes) = kv.get(&radix_meta_key(index_oid, col))? else {
        return Ok((Vec::new(), stats));
    };
    let (root, _, _) = decode_meta(&bytes)?;
    if root == 0 {
        return Ok((Vec::new(), stats));
    }
    let mut out = Vec::new();
    radix_prefix_rec(kv, index_oid, col, root, prefix, &mut out, &mut stats)?;
    stats.candidates = out.len() as u64;
    Ok((out, stats))
}

fn radix_prefix_rec(
    kv: &dyn KvRead,
    index_oid: Oid,
    col: u8,
    node_id: u64,
    rem: &[u8],
    out: &mut Vec<u64>,
    stats: &mut SpGistStats,
) -> Result<()> {
    let raw = kv
        .get(&radix_node_key(index_oid, col, node_id))?
        .ok_or_else(|| PgError::corruption(format!("missing radix node {node_id}")))?;
    match RadixNode::decode(&raw)? {
        RadixNode::Leaf { entries } => {
            stats.leaves_visited += 1;
            for (k, r) in entries {
                if k.starts_with(rem) {
                    out.push(r);
                }
            }
        }
        RadixNode::Inner { prefix, exact, edges } => {
            stats.nodes_visited += 1;
            let shared = prefix.len().min(rem.len());
            if prefix[..shared] != rem[..shared] {
                stats.subtrees_pruned += 1;
                return Ok(());
            }
            if rem.len() <= prefix.len() {
                // Entire subtree shares `rem`; collect all descendants without re-testing bytes.
                out.extend(exact);
                for (_, child) in edges {
                    radix_collect_all(kv, index_oid, col, child, out, stats)?;
                }
            } else {
                let next_byte = rem[prefix.len()];
                let next_rem = &rem[prefix.len() + 1..];
                for (label, child) in edges {
                    if label == next_byte {
                        radix_prefix_rec(kv, index_oid, col, child, next_rem, out, stats)?;
                    } else {
                        stats.subtrees_pruned += 1;
                    }
                }
            }
        }
    }
    Ok(())
}

fn radix_collect_all(
    kv: &dyn KvRead,
    index_oid: Oid,
    col: u8,
    node_id: u64,
    out: &mut Vec<u64>,
    stats: &mut SpGistStats,
) -> Result<()> {
    let raw = kv
        .get(&radix_node_key(index_oid, col, node_id))?
        .ok_or_else(|| PgError::corruption(format!("missing radix node {node_id}")))?;
    match RadixNode::decode(&raw)? {
        RadixNode::Leaf { entries } => {
            stats.leaves_visited += 1;
            out.extend(entries.into_iter().map(|(_, r)| r));
        }
        RadixNode::Inner { exact, edges, .. } => {
            stats.nodes_visited += 1;
            out.extend(exact);
            for (_, child) in edges {
                radix_collect_all(kv, index_oid, col, child, out, stats)?;
            }
        }
    }
    Ok(())
}
