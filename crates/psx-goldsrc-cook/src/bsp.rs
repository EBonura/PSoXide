// SPDX-License-Identifier: GPL-2.0-or-later
//! The BSP version 30 file: its lumps, little-endian readers, and the walks over nodes, leaves
//! and clip nodes that a cook asks about points, boxes and segments.

/// GoldSrc BSP v30 lump indices.
pub const LUMP_ENTITIES: usize = 0;

/// Lump: planes.
pub const LUMP_PLANES: usize = 1;

/// Lump: textures.
pub const LUMP_TEXTURES: usize = 2;

/// Lump: vertices.
pub const LUMP_VERTEXES: usize = 3;

/// Lump: visibility rows.
pub const LUMP_VISIBILITY: usize = 4;

/// Lump: nodes.
pub const LUMP_NODES: usize = 5;

/// Lump: texture placement.
pub const LUMP_TEXINFO: usize = 6;

/// Lump: faces.
pub const LUMP_FACES: usize = 7;

/// Lump: light samples.
pub const LUMP_LIGHTING: usize = 8;

/// Lump: clip nodes.
pub const LUMP_CLIPNODES: usize = 9;

/// Lump: leaves.
pub const LUMP_LEAVES: usize = 10;

/// Lump: marksurfaces.
pub const LUMP_MARKSURFACES: usize = 11;

/// Lump: edges.
pub const LUMP_EDGES: usize = 12;

/// Lump: surfedges.
pub const LUMP_SURFEDGES: usize = 13;

/// Lump: brush models.
pub const LUMP_MODELS: usize = 14;

/// Lumps in the file.
pub const NUM_LUMPS: usize = 15;

/// Bytes of the header: the version and the lump table.
pub const HEADER_LEN: usize = 4 + NUM_LUMPS * 8;

/// On-disk struct sizes (bytes).
pub const SZ_VERTEX: usize = 12;

/// Bytes of an edge record.
pub const SZ_EDGE: usize = 4;

/// Bytes of a surfedge record.
pub const SZ_SURFEDGE: usize = 4;

/// Bytes of a face record.
pub const SZ_FACE: usize = 20;

/// Bytes of a texinfo record.
pub const SZ_TEXINFO: usize = 40;

/// Bytes of a node record.
pub const SZ_NODE: usize = 24;

/// Bytes of a leaf record.
pub const SZ_LEAF: usize = 28;

/// Bytes of a brush model record.
pub const SZ_MODEL: usize = 64;

/// Bytes of a marksurface record.
pub const SZ_MARKSURFACE: usize = 2;

/// Bytes of a plane record.
pub const SZ_PLANE: usize = 20;

/// Bytes of a clip node record.
pub const SZ_CLIPNODE: usize = 8;

/// Offset of the visibility offset in a leaf record.
pub const SZ_LEAF_VISOFS: usize = 4;

/// Offset of the first marksurface in a leaf record.
pub const SZ_LEAF_MARK0: usize = 20;

/// Offset of the first head node in a brush model record.
pub const SZ_MODEL_HEADNODE0: usize = 36;

/// Offset of the leaf count for visibility in a brush model record.
pub const SZ_MODEL_VISLEAFS: usize = 52;

/// The `u16` at `o`, `None` past the end.
#[must_use]
pub fn u16le(b: &[u8], o: usize) -> Option<u16> {
    b.get(o..o + 2).map(|s| u16::from_le_bytes([s[0], s[1]]))
}

/// The `u32` at `o`, `None` past the end.
#[must_use]
pub fn u32le(b: &[u8], o: usize) -> Option<u32> {
    b.get(o..o + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// The `i32` at `o`, `None` past the end.
#[must_use]
pub fn i32le(b: &[u8], o: usize) -> Option<i32> {
    u32le(b, o).map(|v| v as i32)
}

/// The head node of `model` for collision hull `hull` (0 to 3).
#[must_use]
pub fn model_headnode(models: &[u8], model: usize, hull: usize) -> Option<i32> {
    if hull >= 4 {
        return None;
    }
    i32le(
        models,
        model * SZ_MODEL + SZ_MODEL_HEADNODE0 + hull * core::mem::size_of::<i32>(),
    )
}

/// The `f32` at `o`, `None` past the end.
pub fn f32le(b: &[u8], o: usize) -> Option<f32> {
    u32le(b, o).map(f32::from_bits)
}

/// GoldSrc's PVS rows cover `dmodel[0].visleafs`, not every record in the
/// leaf lump. BSP compilers append submodel-only leaves after the world set.
///
/// # Errors
///
/// The model lump is empty or counts more leaves than there are.
pub fn world_visleaf_count(models: &[u8], n_leaves: usize) -> Result<usize, String> {
    let raw = i32le(models, SZ_MODEL_VISLEAFS)
        .ok_or_else(|| "BSP model lump has no world dmodel visleaf count".to_string())?;
    if raw < 0 || raw as usize > n_leaves.saturating_sub(1) {
        return Err(format!(
            "world dmodel visleaf count {raw} exceeds {} non-solid leaf records",
            n_leaves.saturating_sub(1)
        ));
    }
    Ok(raw as usize)
}

/// HLMD keeps the BSP header at 24 bytes: low 16 bits are total leaf records,
/// high 16 bits are world PVS clusters. GoldSrc's map limits fit both fields.
///
/// # Errors
///
/// A count does not fit.
pub fn pack_leaf_counts(n_leaves: usize, n_visleaves: usize) -> Result<u32, String> {
    if n_leaves > u16::MAX as usize || n_visleaves > u16::MAX as usize {
        return Err(format!(
            "HLM leaf counts exceed u16 (records {n_leaves}, visleafs {n_visleaves})"
        ));
    }
    Ok(n_leaves as u32 | ((n_visleaves as u32) << 16))
}

#[derive(Clone, Copy)]
struct Lump {
    ofs: usize,
    len: usize,
}

/// A map file and its lump table.
pub struct Bsp<'a> {
    bytes: &'a [u8],
    lumps: [Lump; NUM_LUMPS],
}

impl<'a> Bsp<'a> {
    /// Reads the header.
    ///
    /// # Errors
    ///
    /// The file is not a version 30 map, or a lump lies outside it.
    pub fn parse(bytes: &'a [u8]) -> Result<Bsp<'a>, String> {
        if bytes.len() < HEADER_LEN {
            return Err(format!(
                "file too small ({} bytes) to be a BSP",
                bytes.len()
            ));
        }
        let version = i32le(bytes, 0).unwrap_or(0);
        if version != 30 {
            return Err(format!(
                "BSP version {} (expected 30 = GoldSrc/Half-Life; 29 = Quake)",
                version
            ));
        }
        let mut lumps = [Lump { ofs: 0, len: 0 }; NUM_LUMPS];
        for i in 0..NUM_LUMPS {
            let base = 4 + i * 8;
            let ofs = i32le(bytes, base).unwrap_or(-1);
            let len = i32le(bytes, base + 4).unwrap_or(-1);
            if ofs < 0 || len < 0 {
                return Err(format!("lump {} has negative offset/length", i));
            }
            let (ofs, len) = (ofs as usize, len as usize);
            if ofs.checked_add(len).is_none_or(|end| end > bytes.len()) {
                return Err(format!(
                    "lump {} (ofs {} len {}) runs past end of file ({})",
                    i,
                    ofs,
                    len,
                    bytes.len()
                ));
            }
            lumps[i] = Lump { ofs, len };
        }
        Ok(Bsp { bytes, lumps })
    }

    /// Bytes in the file.
    #[must_use]
    pub fn file_len(&self) -> usize {
        self.bytes.len()
    }

    /// The bytes of a lump.
    #[must_use]
    pub fn lump(&self, i: usize) -> &[u8] {
        let l = self.lumps[i];
        &self.bytes[l.ofs..l.ofs + l.len]
    }
}

/// Leaf contents: solid.
pub const CONTENTS_SOLID: i16 = -2;

fn bbox_plane_sides(mins: [f32; 3], maxs: [f32; 3], normal: [f32; 3], dist: f32) -> i32 {
    let mut front = 0.0;
    let mut back = 0.0;
    for i in 0..3 {
        if normal[i] >= 0.0 {
            front += normal[i] * maxs[i];
            back += normal[i] * mins[i];
        } else {
            front += normal[i] * mins[i];
            back += normal[i] * maxs[i];
        }
    }

    let mut sides = 0;
    if front >= dist {
        sides |= 1;
    }
    if back < dist {
        sides |= 2;
    }
    sides
}

fn push_leaf(out: &mut Vec<u16>, leaf: i32) {
    if leaf <= 0 || leaf > u16::MAX as i32 {
        return;
    }
    let leaf = leaf as u16;
    if !out.contains(&leaf) {
        out.push(leaf);
    }
}

/// Adds the leaves a box touches below `node_idx`.
pub fn split_bbox_leafs(
    node_idx: i32,
    mins: [f32; 3],
    maxs: [f32; 3],
    nodes: &[u8],
    planes: &[u8],
    out: &mut Vec<u16>,
) {
    if node_idx < 0 {
        push_leaf(out, -node_idx - 1);
        return;
    }
    let ni = node_idx as usize;
    if ni >= nodes.len() / SZ_NODE {
        return;
    }

    let no = ni * SZ_NODE;
    let planenum = i32le(nodes, no).unwrap_or(0).max(0) as usize;
    if planenum >= planes.len() / SZ_PLANE {
        return;
    }
    let po = planenum * SZ_PLANE;
    let normal = [
        f32le(planes, po).unwrap_or(0.0),
        f32le(planes, po + 4).unwrap_or(0.0),
        f32le(planes, po + 8).unwrap_or(0.0),
    ];
    let dist = f32le(planes, po + 12).unwrap_or(0.0);
    let sides = bbox_plane_sides(mins, maxs, normal, dist);
    let child0 = i16::from_le_bytes([nodes[no + 4], nodes[no + 5]]) as i32;
    let child1 = i16::from_le_bytes([nodes[no + 6], nodes[no + 7]]) as i32;
    if sides & 1 != 0 {
        split_bbox_leafs(child0, mins, maxs, nodes, planes, out);
    }
    if sides & 2 != 0 {
        split_bbox_leafs(child1, mins, maxs, nodes, planes, out);
    }
}

/// The leaves an entity's box touches, where it stands and where it moves to.
#[must_use]
pub fn entity_leafs(
    mins: [f32; 3],
    maxs: [f32; 3],
    origin: [f32; 3],
    mv: Option<[f32; 3]>,
    nodes: &[u8],
    planes: &[u8],
) -> Vec<u16> {
    let mut out = Vec::new();
    let add_box = |offset: [f32; 3], out: &mut Vec<u16>| {
        let emins = [
            mins[0] + origin[0] + offset[0],
            mins[1] + origin[1] + offset[1],
            mins[2] + origin[2] + offset[2],
        ];
        let emaxs = [
            maxs[0] + origin[0] + offset[0],
            maxs[1] + origin[1] + offset[1],
            maxs[2] + origin[2] + offset[2],
        ];
        split_bbox_leafs(0, emins, emaxs, nodes, planes, out);
    };

    add_box([0.0; 3], &mut out);
    if let Some(mv) = mv {
        add_box(mv, &mut out);
    }
    out.sort_unstable();
    out
}

/// True when `to`'s PVS bit is set in `from`'s decompressed vis row.
#[must_use]
pub fn leaf_row_sees(
    leaves: &[u8],
    vis: &[u8],
    n_visleaves: usize,
    from: usize,
    to: usize,
) -> bool {
    let n_leaves = leaves.len() / SZ_LEAF;
    if from == 0
        || to == 0
        || from > n_visleaves
        || to > n_visleaves
        || from >= n_leaves
        || to >= n_leaves
    {
        return false;
    }
    let visofs = i32le(leaves, from * SZ_LEAF + SZ_LEAF_VISOFS).unwrap_or(-1);
    if visofs < 0 {
        return true; // no vis data = everything visible
    }
    let bit = to - 1;
    let want_byte = bit >> 3;
    let mut v = visofs as usize;
    let mut c = 0usize;
    while v < vis.len() {
        if vis[v] != 0 {
            if c == want_byte {
                return vis[v] & (1 << (bit & 7)) != 0;
            }
            v += 1;
            c += 1;
        } else {
            v += 1;
            if v >= vis.len() {
                break;
            }
            c += vis[v] as usize;
            if c > want_byte {
                return false; // inside a zero run
            }
            v += 1;
        }
    }
    false
}

/// `point_leaf` from an arbitrary BSP head node (entity brush models own
/// sub-trees of the shared node array; the world tree starts at node 0).
#[must_use]
pub fn point_leaf_from(head: i32, point: [f32; 3], nodes: &[u8], planes: &[u8]) -> i16 {
    let mut node_idx = head;
    let mut guard = 0;
    while node_idx >= 0 && guard < 256 {
        guard += 1;
        let ni = node_idx as usize;
        if ni >= nodes.len() / SZ_NODE {
            return 0;
        }
        let no = ni * SZ_NODE;
        let planenum = i32le(nodes, no).unwrap_or(0).max(0) as usize;
        if planenum >= planes.len() / SZ_PLANE {
            return 0;
        }
        let po = planenum * SZ_PLANE;
        let nx = f32le(planes, po).unwrap_or(0.0);
        let ny = f32le(planes, po + 4).unwrap_or(0.0);
        let nz = f32le(planes, po + 8).unwrap_or(0.0);
        let dist = f32le(planes, po + 12).unwrap_or(0.0);
        let side = point[0] * nx + point[1] * ny + point[2] * nz - dist;
        let child0 = i16::from_le_bytes([nodes[no + 4], nodes[no + 5]]) as i32;
        let child1 = i16::from_le_bytes([nodes[no + 6], nodes[no + 7]]) as i32;
        node_idx = if side >= 0.0 { child0 } else { child1 };
    }
    if node_idx < 0 {
        (-node_idx - 1).clamp(0, i16::MAX as i32) as i16
    } else {
        0
    }
}

/// The leaf a point is in.
#[must_use]
pub fn point_leaf(point: [f32; 3], nodes: &[u8], planes: &[u8]) -> i16 {
    let mut node_idx = 0i32;
    let mut guard = 0;
    while node_idx >= 0 && guard < 256 {
        guard += 1;
        let ni = node_idx as usize;
        if ni >= nodes.len() / SZ_NODE {
            return 0;
        }
        let no = ni * SZ_NODE;
        let planenum = i32le(nodes, no).unwrap_or(0).max(0) as usize;
        if planenum >= planes.len() / SZ_PLANE {
            return 0;
        }
        let po = planenum * SZ_PLANE;
        let nx = f32le(planes, po).unwrap_or(0.0);
        let ny = f32le(planes, po + 4).unwrap_or(0.0);
        let nz = f32le(planes, po + 8).unwrap_or(0.0);
        let dist = f32le(planes, po + 12).unwrap_or(0.0);
        let side = point[0] * nx + point[1] * ny + point[2] * nz - dist;
        let child0 = i16::from_le_bytes([nodes[no + 4], nodes[no + 5]]) as i32;
        let child1 = i16::from_le_bytes([nodes[no + 6], nodes[no + 7]]) as i32;
        node_idx = if side >= 0.0 { child0 } else { child1 };
    }
    if node_idx < 0 {
        (-node_idx - 1).clamp(0, i16::MAX as i32) as i16
    } else {
        0
    }
}

fn clip_plane(clipnodes: &[u8], planes: &[u8], clip_idx: usize) -> Option<([f32; 3], f32)> {
    let co = clip_idx.checked_mul(SZ_CLIPNODE)?;
    if co + SZ_CLIPNODE > clipnodes.len() {
        return None;
    }
    let planenum = i32le(clipnodes, co)?.max(0) as usize;
    let po = planenum.checked_mul(SZ_PLANE)?;
    if po + SZ_PLANE > planes.len() {
        return None;
    }
    Some((
        [
            f32le(planes, po).unwrap_or(0.0),
            f32le(planes, po + 4).unwrap_or(0.0),
            f32le(planes, po + 8).unwrap_or(0.0),
        ],
        f32le(planes, po + 12).unwrap_or(0.0),
    ))
}

fn clip_child(clipnodes: &[u8], clip_idx: usize, child: usize) -> i16 {
    let co = clip_idx * SZ_CLIPNODE + 4 + child * 2;
    i16::from_le_bytes([clipnodes[co], clipnodes[co + 1]])
}

/// The contents of a collision hull at a point.
#[must_use]
pub fn point_contents_raw(clipnodes: &[u8], planes: &[u8], mut node_idx: i16, p: [f32; 3]) -> i16 {
    let mut guard = 0;
    while node_idx >= 0 && guard < 256 {
        guard += 1;
        let ci = node_idx as usize;
        let Some((n, d)) = clip_plane(clipnodes, planes, ci) else {
            return -1;
        };
        let side = p[0] * n[0] + p[1] * n[1] + p[2] * n[2] - d;
        node_idx = if side >= 0.0 {
            clip_child(clipnodes, ci, 0)
        } else {
            clip_child(clipnodes, ci, 1)
        };
    }
    node_idx
}

/// Whether the segment from `a` to `b` stays out of a hull's solid contents.
#[must_use]
pub fn segment_clear_raw(
    clipnodes: &[u8],
    planes: &[u8],
    node_idx: i16,
    p1: [f32; 3],
    p2: [f32; 3],
    depth: u8,
) -> bool {
    if depth > 80 {
        return true;
    }
    if node_idx < 0 {
        return node_idx != CONTENTS_SOLID;
    }
    let ci = node_idx as usize;
    let Some((n, d)) = clip_plane(clipnodes, planes, ci) else {
        return true;
    };
    let t1 = p1[0] * n[0] + p1[1] * n[1] + p1[2] * n[2] - d;
    let t2 = p2[0] * n[0] + p2[1] * n[1] + p2[2] * n[2] - d;
    if t1 >= 0.0 && t2 >= 0.0 {
        return segment_clear_raw(
            clipnodes,
            planes,
            clip_child(clipnodes, ci, 0),
            p1,
            p2,
            depth + 1,
        );
    }
    if t1 < 0.0 && t2 < 0.0 {
        return segment_clear_raw(
            clipnodes,
            planes,
            clip_child(clipnodes, ci, 1),
            p1,
            p2,
            depth + 1,
        );
    }

    let denom = t1 - t2;
    let frac = if denom.abs() <= f32::EPSILON {
        0.0
    } else {
        (t1 / denom).clamp(0.0, 1.0)
    };
    let mid = [
        p1[0] + (p2[0] - p1[0]) * frac,
        p1[1] + (p2[1] - p1[1]) * frac,
        p1[2] + (p2[2] - p1[2]) * frac,
    ];
    let side = t1 < 0.0;
    let near = clip_child(clipnodes, ci, if side { 1 } else { 0 });
    let far = clip_child(clipnodes, ci, if side { 0 } else { 1 });
    if !segment_clear_raw(clipnodes, planes, near, p1, mid, depth + 1) {
        return false;
    }
    if point_contents_raw(clipnodes, planes, far, mid) == CONTENTS_SOLID {
        return false;
    }
    segment_clear_raw(clipnodes, planes, far, mid, p2, depth + 1)
}

/// Whether a player can go from `a` to `b` in a straight line.
#[must_use]
pub fn nav_segment_clear(
    clipnodes: &[u8],
    planes: &[u8],
    hull1_head: i32,
    a: [f32; 3],
    b: [f32; 3],
) -> bool {
    if hull1_head < 0 || hull1_head as usize >= clipnodes.len() / SZ_CLIPNODE {
        return true;
    }
    segment_clear_raw(clipnodes, planes, hull1_head as i16, a, b, 0)
}

/// The texture of a face, 0 when the file names none.
#[must_use]
pub fn tex_id_for_face(faces: &[u8], texinfo: &[u8], face: usize, n_texs: usize) -> usize {
    let ti = u16le(faces, face * SZ_FACE + 10).unwrap_or(0) as usize;
    let tex = i32le(texinfo, ti * SZ_TEXINFO + 32).unwrap_or(-1);
    if tex >= 0 && (tex as usize) < n_texs {
        tex as usize
    } else {
        0
    }
}

/// BSP leaf contents of a sky brush's volume.
pub const CONTENTS_SKY: i32 = -6;

/// The world model's CONTENTS_SKY leaf bounds in world axes (x, z, y),
/// merged while two boxes union to a box or one holds the other. GoldSrc
/// draws the sky only through sky brush faces, which the cook drops as tool
/// faces; the runtime draws the skybox through these volumes instead, so the
/// space the distance cull leaves empty reads as dark rather than as sky.
#[must_use]
pub fn sky_boxes(leaves: &[u8], n_visleaves: usize) -> Vec<[i16; 6]> {
    let n = n_visleaves.min((leaves.len() / SZ_LEAF).saturating_sub(1));
    let mut boxes = Vec::new();
    for leaf in 1..=n {
        let o = leaf * SZ_LEAF;
        if i32le(leaves, o) != Some(CONTENTS_SKY) {
            continue;
        }
        let r = |i: usize| i16::from_le_bytes([leaves[o + 8 + 2 * i], leaves[o + 9 + 2 * i]]);
        boxes.push([r(0), r(2), r(1), r(3), r(5), r(4)]);
    }
    merge_boxes(boxes)
}

/// Merge axis-aligned boxes `[min x, min y, min z, max x, max y, max z]`
/// until no pair unions to a box: one inside the other, or equal extents on
/// two axes and touching or overlapping on the third.
#[must_use]
pub fn merge_boxes(mut boxes: Vec<[i16; 6]>) -> Vec<[i16; 6]> {
    let contains =
        |a: &[i16; 6], b: &[i16; 6]| (0..3).all(|k| a[k] <= b[k] && a[k + 3] >= b[k + 3]);
    'again: loop {
        for i in 0..boxes.len() {
            for j in i + 1..boxes.len() {
                let (a, b) = (boxes[i], boxes[j]);
                let same: Vec<usize> = (0..3)
                    .filter(|&k| a[k] == b[k] && a[k + 3] == b[k + 3])
                    .collect();
                let joins = same.len() == 2 && {
                    let k = 3 - same[0] - same[1];
                    a[k] <= b[k + 3] && b[k] <= a[k + 3]
                };
                if contains(&a, &b) || contains(&b, &a) || joins {
                    boxes[i] = [
                        a[0].min(b[0]),
                        a[1].min(b[1]),
                        a[2].min(b[2]),
                        a[3].max(b[3]),
                        a[4].max(b[4]),
                        a[5].max(b[5]),
                    ];
                    boxes.remove(j);
                    continue 'again;
                }
            }
        }
        return boxes;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn world_pvs_count_comes_from_dmodel_not_leaf_lump() {
        let mut models = vec![0u8; SZ_MODEL];
        models[SZ_MODEL_VISLEAFS..SZ_MODEL_VISLEAFS + 4].copy_from_slice(&856i32.to_le_bytes());

        assert_eq!(world_visleaf_count(&models, 1326).unwrap(), 856);
        assert!(world_visleaf_count(&models, 800).is_err());
    }

    #[test]
    fn hlmd_leaf_counts_pack_without_growing_bsp_header() {
        let packed = pack_leaf_counts(1326, 856).unwrap();
        assert_eq!(packed & 0xffff, 1326);
        assert_eq!(packed >> 16, 856);
        assert!(pack_leaf_counts(u16::MAX as usize + 1, 856).is_err());
    }

    #[test]
    fn pvs_lookup_rejects_submodel_only_leaf_records() {
        let mut leaves = vec![0u8; 4 * SZ_LEAF];
        leaves[SZ_LEAF + SZ_LEAF_VISOFS..SZ_LEAF + SZ_LEAF_VISOFS + 4]
            .copy_from_slice(&0i32.to_le_bytes());
        let vis = [0b0000_0111];

        assert!(leaf_row_sees(&leaves, &vis, 2, 1, 2));
        assert!(!leaf_row_sees(&leaves, &vis, 2, 1, 3));
        assert!(!leaf_row_sees(&leaves, &vis, 2, 3, 1));
    }

    #[test]
    fn entity_leafs_split_by_bsp_plane() {
        let mut planes = Vec::new();
        planes.extend_from_slice(&1.0f32.to_le_bytes());
        planes.extend_from_slice(&0.0f32.to_le_bytes());
        planes.extend_from_slice(&0.0f32.to_le_bytes());
        planes.extend_from_slice(&0.0f32.to_le_bytes());
        planes.extend_from_slice(&0i32.to_le_bytes());

        let mut nodes = Vec::new();
        nodes.extend_from_slice(&0i32.to_le_bytes()); // planenum
        nodes.extend_from_slice(&(-2i16).to_le_bytes()); // front -> leaf 1
        nodes.extend_from_slice(&(-3i16).to_le_bytes()); // back -> leaf 2
        nodes.resize(SZ_NODE, 0);

        let front = entity_leafs(
            [1.0, -1.0, -1.0],
            [2.0, 1.0, 1.0],
            [0.0; 3],
            None,
            &nodes,
            &planes,
        );
        assert_eq!(front, vec![1]);

        let crossing = entity_leafs(
            [-1.0, -1.0, -1.0],
            [1.0, 1.0, 1.0],
            [0.0; 3],
            None,
            &nodes,
            &planes,
        );
        assert_eq!(crossing, vec![1, 2]);

        assert_eq!(point_leaf([8.0, 0.0, 0.0], &nodes, &planes), 1);
        assert_eq!(point_leaf([-8.0, 0.0, 0.0], &nodes, &planes), 2);
    }

    #[test]
    fn rejects_wrong_version() {
        let mut buf = vec![0u8; HEADER_LEN];
        buf[..4].copy_from_slice(&29i32.to_le_bytes()); // Quake, not GoldSrc
        assert!(Bsp::parse(&buf).is_err());
    }

    #[test]
    fn rejects_overrunning_lump() {
        let mut buf = vec![0u8; HEADER_LEN];
        buf[..4].copy_from_slice(&30i32.to_le_bytes());
        // lump 0: ofs=0, len=huge -> must be rejected, not panic.
        buf[4..8].copy_from_slice(&0i32.to_le_bytes());
        buf[8..12].copy_from_slice(&1_000_000i32.to_le_bytes());
        assert!(Bsp::parse(&buf).is_err());
    }

    #[test]
    fn sky_boxes_merge_split_leaves_and_swap_to_world_axes() {
        // Three world leaves after leaf 0: two halves of one sky brush split
        // along x, and an empty leaf.
        let mut leaves = vec![0u8; SZ_LEAF * 4];
        let mut leaf = |i: usize, contents: i32, mins: [i16; 3], maxs: [i16; 3]| {
            let o = i * SZ_LEAF;
            leaves[o..o + 4].copy_from_slice(&contents.to_le_bytes());
            for (k, v) in mins.iter().chain(maxs.iter()).enumerate() {
                leaves[o + 8 + 2 * k..o + 10 + 2 * k].copy_from_slice(&v.to_le_bytes());
            }
        };
        leaf(1, CONTENTS_SKY, [0, 10, 200], [64, 20, 264]);
        leaf(2, CONTENTS_SKY, [64, 10, 200], [128, 20, 264]);
        leaf(3, -1, [0, 0, 0], [128, 128, 128]);
        // HL (x, y, z) -> world (x, z, y).
        assert_eq!(sky_boxes(&leaves, 3), vec![[0, 200, 10, 128, 264, 20]]);
        // Leaves past the world model's visleafs belong to brush models.
        assert_eq!(sky_boxes(&leaves, 1), vec![[0, 200, 10, 64, 264, 20]]);
    }

    #[test]
    fn merge_boxes_keeps_boxes_that_do_not_union_to_a_box() {
        let l_shape = vec![[0, 0, 0, 10, 10, 10], [10, 0, 0, 20, 5, 10]];
        assert_eq!(merge_boxes(l_shape.clone()), l_shape);
        let inside = vec![[0, 0, 0, 10, 10, 10], [2, 2, 2, 5, 5, 5]];
        assert_eq!(merge_boxes(inside), vec![[0, 0, 0, 10, 10, 10]]);
    }

    #[test]
    fn reads_all_four_dmodel_headnodes_at_their_goldsrc_offsets() {
        let mut models = vec![0u8; SZ_MODEL];
        for (hull, value) in [101i32, 202, 303, 404].into_iter().enumerate() {
            let off = SZ_MODEL_HEADNODE0 + hull * core::mem::size_of::<i32>();
            models[off..off + 4].copy_from_slice(&value.to_le_bytes());
        }

        assert_eq!(model_headnode(&models, 0, 0), Some(101));
        assert_eq!(model_headnode(&models, 0, 1), Some(202));
        assert_eq!(model_headnode(&models, 0, 2), Some(303));
        assert_eq!(model_headnode(&models, 0, 3), Some(404));
        assert_eq!(model_headnode(&models, 0, 4), None);
    }
}
