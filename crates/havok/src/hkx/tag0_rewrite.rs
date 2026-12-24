//! TAG0 (Havok 2016+ tagged binary) rewriter: the file's items as owned byte blocks, so callers can resize arrays and strings.
//! DATA is laid out again from the items, ITEM offsets and every PTCH site are recomputed; the type sections stay as they are.
//!
//! Pointers inside DATA are item indices, so moving items never touches them; a caller that adds items appends them
//! and adds the PTCH sites of any pointer it writes.

use super::tagfile::{TagTypeRegistry, parse_tagfile};
use crate::error::{HavokError, HavokResult};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag0Item {
    /// The ITEM entry's top byte (kind << 4 | flags).
    pub head: u8,
    pub type_id: usize,
    pub count: usize,
    /// `count` elements of the type's size (empty for the null item and notes without payload).
    pub data: Vec<u8>,
    pub align: usize,
    /// Bytes between the previous item and this one (padding, or tail bytes the type size misses).
    pub lead: Vec<u8>,
    pub empty_offset: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag0PatchGroup {
    pub type_id: u32,
    /// Pointer sites as (item index, byte offset inside the item).
    pub sites: Vec<(usize, usize)>,
}

#[derive(Debug, Clone)]
enum Hff {
    Leaf { tag: [u8; 4], flags: u8, content: Vec<u8> },
    Node { tag: [u8; 4], flags: u8, children: Vec<Hff> },
}

#[derive(Debug, Clone)]
pub struct Tag0 {
    tree: Hff,
    pub registry: TagTypeRegistry,
    pub items: Vec<Tag0Item>,
    pub patches: Vec<Tag0PatchGroup>,
    ptch_tail: Vec<u8>,
    data_tail: usize,
    /// Item indices in DATA order; items appended later go after these.
    order: Vec<usize>,
}

fn invalid(message: impl Into<String>) -> HavokError {
    HavokError::InvalidInput(message.into())
}

fn u32_le(data: &[u8], at: usize) -> HavokResult<u32> {
    data.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).ok_or_else(|| invalid(format!("TAG0: u32 at {at} out of range")))
}

fn parse_hff(data: &[u8], mut at: usize, end: usize) -> HavokResult<Vec<Hff>> {
    let mut out = Vec::new();
    while at + 8 <= end {
        let packed = u32::from_be_bytes(data[at..at + 4].try_into().unwrap());
        let (flags, size) = ((packed >> 24) as u8 & 0xC0, (packed & 0x3FFF_FFFF) as usize);
        if size < 8 || at + size > end {
            return Err(invalid(format!("TAG0: bad section header at {at}")));
        }
        let tag: [u8; 4] = data[at + 4..at + 8].try_into().unwrap();
        out.push(match flags & 0x40 {
            0 => Hff::Node { tag, flags, children: parse_hff(data, at + 8, at + size)? },
            _ => Hff::Leaf { tag, flags, content: data[at + 8..at + size].to_vec() },
        });
        at += size;
    }
    if data[at..end].iter().any(|b| *b != 0) {
        return Err(invalid(format!("TAG0: trailing bytes at {at}")));
    }
    Ok(out)
}

fn write_hff(node: &Hff, out: &mut Vec<u8>) {
    let start = out.len();
    out.extend_from_slice(&[0; 8]);
    let (tag, flags) = match node {
        Hff::Leaf { tag, flags, content } => {
            out.extend_from_slice(content);
            (tag, flags)
        }
        Hff::Node { tag, flags, children } => {
            for child in children {
                write_hff(child, out);
            }
            (tag, flags)
        }
    };
    let size = (out.len() - start) as u32;
    out[start..start + 4].copy_from_slice(&((u32::from(*flags) << 24) | size).to_be_bytes());
    out[start + 4..start + 8].copy_from_slice(tag);
}

fn find_mut<'a>(nodes: &'a mut [Hff], path: &[&[u8; 4]]) -> Option<&'a mut Vec<u8>> {
    let (first, rest) = path.split_first()?;
    nodes.iter_mut().find_map(|node| match node {
        Hff::Leaf { tag, content, .. } if tag == *first && rest.is_empty() => Some(content),
        Hff::Node { tag, children, .. } if tag == *first => find_mut(children, rest),
        _ => None,
    })
}

/// A type's element size. The registry gives the math types (`hkVector4`, `hkQsTransform`, ...) size 0; theirs is their parent's,
/// else the end of their last field.
pub fn resolved_size(registry: &TagTypeRegistry, id: usize) -> usize {
    let Some(t) = registry.types.get(id) else { return 0 };
    if t.size > 0 || id == 0 {
        return t.size;
    }
    if t.parent_id != 0 && t.parent_id != id {
        let parent = resolved_size(registry, t.parent_id);
        if parent > 0 {
            return parent;
        }
    }
    t.fields.iter().map(|f| f.offset + resolved_size(registry, f.type_id)).max().unwrap_or(0)
}

fn align_up(at: usize, align: usize) -> usize {
    at.div_ceil(align.max(1)) * align.max(1)
}

impl Tag0 {
    pub fn parse(blob: &[u8]) -> HavokResult<Self> {
        let tagfile = parse_tagfile(blob)?;
        let mut roots = parse_hff(blob, 0, blob.len())?;
        let [tree] = <[Hff; 1]>::try_from(std::mem::take(&mut roots)).map_err(|_| invalid("TAG0: expected one root section"))?;
        let mut tree_vec = vec![tree];
        let data = find_mut(&mut tree_vec, &[b"TAG0", b"DATA"]).ok_or_else(|| invalid("TAG0: no DATA"))?.clone();
        let item_raw = find_mut(&mut tree_vec, &[b"TAG0", b"INDX", b"ITEM"]).ok_or_else(|| invalid("TAG0: no ITEM"))?.clone();
        let ptch_raw = find_mut(&mut tree_vec, &[b"TAG0", b"INDX", b"PTCH"]).cloned().unwrap_or_default();
        let type_size = |id: usize| resolved_size(&tagfile.type_registry, id);

        let mut items = Vec::new();
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for chunk in item_raw.chunks_exact(12) {
            let packed = u32::from_le_bytes(chunk[..4].try_into().unwrap());
            let (offset, count) = (u32_le(chunk, 4)? as usize, u32_le(chunk, 8)? as usize);
            let type_id = (packed & 0x00FF_FFFF) as usize;
            let len = if type_id == 0 { 0 } else { type_size(type_id) * count };
            let bytes = data.get(offset..offset + len).ok_or_else(|| invalid(format!("TAG0: item at {offset}+{len} outside DATA")))?.to_vec();
            spans.push((offset, len));
            items.push(Tag0Item { head: (packed >> 24) as u8, type_id, count, data: bytes, align: 1, lead: Vec::new(), empty_offset: if len == 0 { offset } else { 0 } });
        }
        // Each item keeps the bytes between the previous item and itself, and its alignment (the
        // largest power of two <= 16 its offset satisfies), so an unedited file lays out as it came.
        let mut order: Vec<usize> = (0..items.len()).filter(|i| spans[*i].1 > 0).collect();
        order.sort_by_key(|i| spans[*i].0);
        let mut end = 0;
        for &i in &order {
            let (offset, len) = spans[i];
            if offset < end {
                return Err(invalid(format!("TAG0: item {i} at {offset} overlaps the previous one (ends {end})")));
            }
            items[i].align = [16, 8, 4, 2, 1].into_iter().find(|a| offset % a == 0).unwrap();
            items[i].lead = data[end..offset].to_vec();
            end = offset + len;
        }
        let data_tail = data.len().checked_sub(end).ok_or_else(|| invalid("TAG0: items overrun DATA"))?;

        let locate = |site: usize| spans.iter().position(|(o, l)| *l > 0 && site >= *o && site < o + l).map(|i| (i, site - spans[i].0));
        let values: Vec<u32> = ptch_raw.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
        let (mut patches, mut cur) = (Vec::new(), 0);
        while cur + 2 <= values.len() {
            let (type_id, n) = (values[cur], values[cur + 1] as usize);
            if n == 0 || cur + 2 + n > values.len() {
                break;
            }
            let sites = values[cur + 2..cur + 2 + n].iter().map(|s| locate(*s as usize).ok_or_else(|| invalid(format!("TAG0: PTCH site {s} is in no item")))).collect::<HavokResult<_>>()?;
            patches.push(Tag0PatchGroup { type_id, sites });
            cur += 2 + n;
        }
        let ptch_tail = ptch_raw[cur * 4..].to_vec();
        Ok(Self { tree: tree_vec.pop().unwrap(), registry: tagfile.type_registry, items, patches, ptch_tail, data_tail, order })
    }

    pub fn type_size(&self, id: usize) -> usize {
        resolved_size(&self.registry, id)
    }

    /// Drops the items `drop` marks (missing entries keep theirs) and renumbers every PTCH site's pointer. Returns old index -> new index.
    /// A kept pointer to a dropped item is an error.
    pub fn remove_items(&mut self, drop: &[bool]) -> HavokResult<Vec<Option<usize>>> {
        let mut next = 0;
        let remap: Vec<Option<usize>> = (0..self.items.len())
            .map(|i| {
                (!drop.get(i).copied().unwrap_or(false)).then(|| {
                    next += 1;
                    next - 1
                })
            })
            .collect();
        for group in &mut self.patches {
            group.sites.retain(|(item, _)| remap[*item].is_some());
            for (item, at) in &mut group.sites {
                let data = &mut self.items[*item].data;
                let target = u32_le(data, *at)? as usize;
                let moved = remap.get(target).copied().flatten().ok_or_else(|| invalid(format!("TAG0: item {item} points at dropped item {target}")))?;
                data[*at..*at + 4].copy_from_slice(&(moved as u32).to_le_bytes());
                *item = remap[*item].unwrap();
            }
        }
        self.order = self.order.iter().filter_map(|i| remap[*i]).collect();
        let mut index = 0;
        self.items.retain(|_| {
            index += 1;
            remap[index - 1].is_some()
        });
        Ok(remap)
    }

    pub fn type_name(&self, id: usize) -> &str {
        self.registry.types.get(id).map_or("", |t| t.name.as_str())
    }

    pub fn field_offset(&self, mut type_id: usize, field: &str) -> Option<usize> {
        while let Some(t) = self.registry.types.get(type_id) {
            if let Some(f) = t.fields.iter().find(|f| f.name == field) {
                return Some(f.offset);
            }
            if t.parent_id == 0 || t.parent_id == type_id {
                return None;
            }
            type_id = t.parent_id;
        }
        None
    }

    pub fn write(&self) -> HavokResult<Vec<u8>> {
        let mut data = Vec::new();
        // Payload-less items keep their ITEM offset (it addresses nothing).
        let mut offsets: Vec<usize> = self.items.iter().map(|item| item.empty_offset).collect();
        let appended = (0..self.items.len()).filter(|i| !self.order.contains(i));
        for i in self.order.iter().copied().chain(appended) {
            let item = &self.items[i];
            if item.data.is_empty() {
                continue;
            }
            data.extend_from_slice(&item.lead);
            data.resize(align_up(data.len(), item.align), 0);
            offsets[i] = data.len();
            data.extend_from_slice(&item.data);
        }
        data.resize(data.len() + self.data_tail, 0);
        let mut item_raw = Vec::with_capacity(self.items.len() * 12);
        for (item, offset) in self.items.iter().zip(&offsets) {
            let packed = (u32::from(item.head) << 24) | (item.type_id as u32 & 0x00FF_FFFF);
            item_raw.extend_from_slice(&packed.to_le_bytes());
            item_raw.extend_from_slice(&(*offset as u32).to_le_bytes());
            item_raw.extend_from_slice(&(item.count as u32).to_le_bytes());
        }
        let mut ptch = Vec::new();
        // A group left empty (its sites' items dropped) is not written: a 0 count ends PTCH.
        for group in self.patches.iter().filter(|g| !g.sites.is_empty()) {
            ptch.extend_from_slice(&group.type_id.to_le_bytes());
            ptch.extend_from_slice(&(group.sites.len() as u32).to_le_bytes());
            let mut sites = group.sites.iter().map(|(item, at)| offsets.get(*item).map(|base| (base + at) as u32).ok_or_else(|| invalid(format!("TAG0: PTCH site in missing item {item}")))).collect::<HavokResult<Vec<_>>>()?;
            sites.sort_unstable();
            for site in sites {
                ptch.extend_from_slice(&site.to_le_bytes());
            }
        }
        ptch.extend_from_slice(&self.ptch_tail);
        let mut tree = vec![self.tree.clone()];
        *find_mut(&mut tree, &[b"TAG0", b"DATA"]).unwrap() = data;
        *find_mut(&mut tree, &[b"TAG0", b"INDX", b"ITEM"]).unwrap() = item_raw;
        if let Some(raw) = find_mut(&mut tree, &[b"TAG0", b"INDX", b"PTCH"]) {
            *raw = ptch;
        }
        let mut out = Vec::new();
        write_hff(&tree[0], &mut out);
        Ok(out)
    }
}
