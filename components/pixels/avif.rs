/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A minimal ISO Base Media File Format reader for AVIF, covering `avif` still
//! images and `avis` animated sequences.
//!
//! AVIF stores an AV1 elementary stream as ISOBMFF *items* (still images) or
//! *samples* (sequences), so this module only unpacks containers: it hands OBU
//! payloads plus the CICP metadata needed to turn them into RGBA8 back to
//! [`crate::decoding`].
//!
//! Every read is bounds-checked and returns `Option`, so a truncated or hostile
//! file yields an error instead of indexing out of bounds.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::ffi::{c_int, c_uint};
use std::mem::MaybeUninit;
use std::ptr;
use std::ptr::NonNull;
use std::slice;

use image::AnimationDecoder;
use image::ColorType;
use image::Delay;
use image::Frame;
use image::Frames;
use image::ImageDecoder;
use image::ImageError;
use image::ImageFormat;
use image::ImageResult;
use image::RgbaImage;
use image::error::DecodingError;
use image::error::ImageFormatHint;
use image::metadata::LoopCount;
use rav1d::include::dav1d::data::Dav1dData;
use rav1d::include::dav1d::dav1d::Dav1dContext;
use rav1d::include::dav1d::dav1d::Dav1dLogger;
use rav1d::include::dav1d::dav1d::Dav1dSettings;
use rav1d::include::dav1d::headers::DAV1D_MC_UNKNOWN;
use rav1d::include::dav1d::headers::DAV1D_PIXEL_LAYOUT_I400;
use rav1d::include::dav1d::headers::DAV1D_PIXEL_LAYOUT_I420;
use rav1d::include::dav1d::headers::DAV1D_PIXEL_LAYOUT_I422;
use rav1d::include::dav1d::headers::DAV1D_PIXEL_LAYOUT_I444;
use rav1d::include::dav1d::headers::Dav1dSequenceHeader;
use rav1d::include::dav1d::picture::Dav1dPicture;
use rav1d::src::lib::dav1d_close;
use rav1d::src::lib::dav1d_data_create;
use rav1d::src::lib::dav1d_data_unref;
use rav1d::src::lib::dav1d_default_settings;
use rav1d::src::lib::dav1d_get_picture;
use rav1d::src::lib::dav1d_open;
use rav1d::src::lib::dav1d_picture_unref;
use rav1d::src::lib::dav1d_send_data;
use yuv::YuvPlanarImage;
use yuv::YuvRange;
use yuv::YuvStandardMatrix;

// The allocation rule for one file, which every loop in this module holds.
//
// The memory a file of `L` bytes can make this module allocate is bounded by
// the file's length and the constants below, never by a count or a length the
// file states on its own:
//
// * A *table* (the item map, the extent list, the sample, chunk and duration
//   lists, the `iref` edges, the track list) gains an entry only when the box
//   holds the bytes that name it, so its size is a constant times `L`, and each
//   list is additionally capped by one of `MAX_ITEMS`, `MAX_SAMPLES`,
//   `MAX_EXTENTS`, `MAX_ILOC_EXTENTS`, `MAX_PROPERTIES` or `MAX_TRACKS`. The
//   duration list stops at the sample count its track already reached. An
//   entry that costs no bytes at all, such as an `iloc` extent whose offset,
//   length and index fields are all zero-width, is refused.
// * A *payload* (an item's bytes, a sample's bytes) is stored once in the
//   container it comes from, so the extents of one item, and the samples of one
//   track, together name at most the length of that container. Both loops keep a
//   running total and refuse the item or the track before copying the byte that
//   would cross it.
// * `idat` is a copy of bytes that are already in the file, so it is capped by
//   both `L` and `MAX_IDAT`.
// * Pixels are not stored in the file, so they are capped by the output budget
//   instead: `MAX_OUTPUT` for one RGBA8 frame and `MAX_SEQUENCE_OUTPUT` for a
//   whole sequence. `fits_output` runs in `parse`, and also inside `still_image`
//   and `sequence` before any payload is copied, wherever the container has
//   already named a size and a sample count.
//
// Every addition or multiplication of file-supplied numbers uses `checked_*` or
// a wider type, so the bounds hold on a 32-bit target too.

/// Caps that stop a truncated stream from driving unbounded allocation before
/// the payloads it points at have been read.
const MAX_ITEMS: usize = 4096;
const MAX_SAMPLES: usize = 8192;
const MAX_EXTENTS: u32 = 4096;
/// The extent entries one `iloc` may declare in all. `resolve_extents` will not
/// take more than `MAX_EXTENTS` for the one item it needs, so the reader gains
/// nothing from a longer table, and without this cap the two limits above
/// multiply: 4096 items of 4096 extents is 256 MiB of pairs.
const MAX_ILOC_EXTENTS: usize = MAX_EXTENTS as usize;
const MAX_PROPERTIES: usize = 256;
const MAX_IDAT: usize = 64 * 1024 * 1024;
/// An `avis` sequence has one color track and at most one auxiliary alpha
/// track, and each carries a sample table capped at `MAX_SAMPLES`, so the count
/// of tracks has to be capped as well or the tables multiply.
const MAX_TRACKS: usize = 8;

/// The largest picture rav1d may decode, counted in pixels because that is how
/// dav1d defines the setting. It matches the biggest frame `parse` lets the
/// container declare and is far short of the 65536x65536 an AV1 header can name.
const MAX_FRAME_PIXELS: c_uint = (MAX_OUTPUT / 4) as c_uint;

/// The room one RGBA8 frame may need, matching the limit `decoding.rs` gives PNG.
const MAX_OUTPUT: u64 = 64 * 1024 * 1024;

/// The same room, summed over every frame of a sequence, because animated images
/// are held in one buffer.
const MAX_SEQUENCE_OUTPUT: u64 = 256 * 1024 * 1024;

/// The AV1 OBU payload of one picture, with its alpha payload if the file has
/// an auxiliary alpha image.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AvifFrame {
    pub(crate) color: Vec<u8>,
    pub(crate) alpha: Option<Vec<u8>>,
    /// How long this frame is displayed, in milliseconds.
    pub(crate) duration_ms: u32,
}

/// Everything an AVIF file declares about the pictures it holds.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Avif {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) frames: Vec<AvifFrame>,
    /// Whether an `iref` `prem` edge says the color is multiplied by its alpha.
    /// AVIF without that edge stores the two independently.
    pub(crate) alpha_is_premultiplied: bool,
    /// CICP values from the container. The AV1 bitstream carries its own copy,
    /// which takes precedence when decoding, so these are only the fallback.
    pub(crate) matrix_coefficients: Option<u16>,
    pub(crate) bit_depth: Option<u8>,
    pub(crate) full_range: Option<bool>,
}

impl Avif {
    pub(crate) fn is_animated(&self) -> bool {
        self.frames.len() > 1
    }

    fn has_alpha(&self) -> bool {
        self.frames.iter().any(|frame| frame.alpha.is_some())
    }
}

/// A forward-only byte window that cannot read past the end of its buffer.
#[derive(Clone, Copy)]
struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(len)?;
        let out = self.buf.get(self.pos..end)?;
        self.pos = end;
        Some(out)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.read(1)?[0])
    }

    fn u16(&mut self) -> Option<u16> {
        let b = self.read(2)?;
        Some(u16::from_be_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Option<u32> {
        let b = self.read(4)?;
        Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> Option<u64> {
        let b = self.read(8)?;
        Some(u64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    /// A big-endian integer occupying `size` bytes, which is how ISOBMFF
    /// declares the variable-width `iloc` offset, length and base-offset
    /// fields. `size` is only ever 0, 4 or 8 in a valid file.
    fn wide(&mut self, size: u8) -> Option<u64> {
        match size {
            0 => Some(0),
            4 => self.u32().map(u64::from),
            8 => self.u64(),
            _ => None,
        }
    }

    /// Consume a NUL-terminated string, which ISOBMFF uses for `auxC`.
    fn cstring(&mut self) -> Option<&'a [u8]> {
        let rest = self.buf.get(self.pos..)?;
        let end = rest.iter().position(|byte| *byte == 0)?;
        self.pos += end + 1;
        Some(&rest[..end])
    }

    fn skip(&mut self, len: usize) -> Option<()> {
        self.read(len).map(|_| ())
    }
}

/// One box: its four-character type and the bytes up to the next box.
#[derive(Clone, Copy)]
struct BoxRef<'a> {
    ty: [u8; 4],
    payload: &'a [u8],
}

impl<'a> BoxRef<'a> {
    /// A fullbox puts a version byte and three flag bytes before its body.
    fn fullbox(&self) -> Option<(u8, Cursor<'a>)> {
        let version = *self.payload.first()?;
        let body = self.payload.get(4..)?;
        Some((version, Cursor::new(body)))
    }
}

/// Iterates the direct children of a box. A size that cannot be trusted ends
/// the sequence instead of skipping arbitrary bytes, so the caller simply
/// misses the boxes it needed and reports an error.
struct Boxes<'a> {
    rest: &'a [u8],
}

impl<'a> Boxes<'a> {
    fn new(payload: &'a [u8]) -> Self {
        Self { rest: payload }
    }
}

impl<'a> Iterator for Boxes<'a> {
    type Item = BoxRef<'a>;

    fn next(&mut self) -> Option<BoxRef<'a>> {
        if self.rest.len() < 8 {
            self.rest = &[];
            return None;
        }
        let declared = u32::from_be_bytes([self.rest[0], self.rest[1], self.rest[2], self.rest[3]]);
        let ty = [self.rest[4], self.rest[5], self.rest[6], self.rest[7]];

        let mut header = 8usize;
        let total = if declared == 1 {
            let large = self.rest.get(8..16)?;
            header = 16;
            usize::try_from(u64::from_be_bytes([
                large[0], large[1], large[2], large[3], large[4], large[5], large[6], large[7],
            ]))
            .ok()?
        } else if declared == 0 {
            // Zero means "the rest of the enclosing box".
            self.rest.len()
        } else {
            declared as usize
        };

        if total < header || total > self.rest.len() {
            self.rest = &[];
            return None;
        }
        let payload = self.rest.get(header..total)?;
        self.rest = self.rest.get(total..)?;
        Some(BoxRef { ty, payload })
    }
}

fn find_box<'a>(parent: &'a [u8], ty: &[u8; 4]) -> Option<BoxRef<'a>> {
    Boxes::new(parent).find(|candidate| &candidate.ty == ty)
}

/// The `iprp` properties this reader cares about, gathered per item.
#[derive(Clone, Default, PartialEq, Eq)]
struct PropSet {
    ispe: Option<(u32, u32)>,
    bit_depth: Option<u8>,
    matrix_coefficients: Option<u16>,
    full_range: Option<bool>,
    alpha: bool,
    /// `irot` or `imir` is present; we do not apply transforms, so such a file
    /// would be shown unrotated.
    transformed: bool,
}

const AUX_ALPHA: &[u8] = b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha";

impl PropSet {
    fn absorb(&mut self, other: &PropSet) {
        self.ispe = self.ispe.or(other.ispe);
        self.bit_depth = self.bit_depth.or(other.bit_depth);
        self.matrix_coefficients = self.matrix_coefficients.or(other.matrix_coefficients);
        self.full_range = self.full_range.or(other.full_range);
        self.alpha |= other.alpha;
        self.transformed |= other.transformed;
    }

    /// Read the boxes inside an `ipco` or an `av01` sample entry, all of which
    /// use the same property vocabulary.
    fn from_containers(payload: &[u8]) -> Self {
        let mut set = Self::default();
        for property in Boxes::new(payload).take(MAX_PROPERTIES) {
            set.absorb(&property_of(&property));
        }
        set
    }
}

/// Decode a single `ipco` child into the properties we use.
fn property_of(property: &BoxRef<'_>) -> PropSet {
    let mut set = PropSet::default();
    match &property.ty {
        b"ispe" => {
            if let Some((_, mut body)) = property.fullbox() {
                let width = body.u32();
                let height = body.u32();
                set.ispe = width.zip(height).filter(|(w, h)| *w > 0 && *h > 0);
            }
        },
        b"pixi" => {
            if let Some((_, mut body)) = property.fullbox() {
                // Every channel of an AVIF picture shares one bit depth, so the
                // first is representative. `channel_count` is checked so that a
                // zero-channel box cannot be read as if it declared a depth.
                let channels = body.u8();
                let depth = body.u8();
                if channels.is_some_and(|count| count > 0) {
                    set.bit_depth = depth;
                }
            }
        },
        b"colr" => {
            // `colr` names its flavour before its body; only `nclx` carries the
            // CICP triple, while `rICC` and `nclf` hold an ICC profile, which we
            // do not apply.
            if !property.payload.starts_with(b"nclx") {
                return set;
            }
            let mut cicp = match property.payload.get(8..) {
                Some(body) => Cursor::new(body),
                None => return set,
            };
            // Two u16 for primaries and transfer, then the matrix and the
            // bit-field whose high bit is the full-range flag.
            let _ = cicp.u16();
            let _ = cicp.u16();
            let matrix = cicp.u16();
            let bits = cicp.u8();
            if let (Some(matrix), Some(bits)) = (matrix, bits) {
                set.matrix_coefficients = Some(matrix);
                set.full_range = Some(bits & 0x80 != 0);
            }
        },
        b"auxC" => {
            if let Some((_, mut body)) = property.fullbox() {
                set.alpha = body.cstring().is_some_and(|aux| aux == AUX_ALPHA);
            }
        },
        b"irot" | b"imir" => set.transformed = true,
        _ => {},
    }
    set
}

/// An item's payload location and the properties attached to it.
#[derive(Default)]
struct Item {
    kind: Option<[u8; 4]>,
    /// `iloc` construction method: 0 addresses the file, 1 addresses `idat`.
    construction: u8,
    extents: Vec<(u64, u64)>,
    properties: PropSet,
}

/// The item-level metadata that a `meta` box declares.
struct Meta {
    primary: Option<u32>,
    items: HashMap<u32, Item>,
    /// `iref` `auxl` edges, as `(from, to)` pairs.
    alpha_edges: Vec<(u32, u32)>,
    /// `iref` `prem` edges, which state that a color item is multiplied by the
    /// alpha item it points at. Without one, alpha and color are independent.
    premultiplied_edges: Vec<(u32, u32)>,
    idat: Vec<u8>,
}

fn read_meta(meta: &BoxRef<'_>) -> Option<Meta> {
    // `meta` is a fullbox, so its children begin four bytes into its payload.
    let body = meta.payload.get(4..)?;

    let mut parsed = Meta {
        primary: None,
        items: HashMap::new(),
        alpha_edges: Vec::new(),
        premultiplied_edges: Vec::new(),
        idat: Vec::new(),
    };
    let mut locations: HashMap<u32, (u8, Vec<(u64, u64)>)> = HashMap::new();
    let mut kinds: HashMap<u32, [u8; 4]> = HashMap::new();
    let mut container: Vec<PropSet> = Vec::new();
    let mut associations: HashMap<u32, Vec<usize>> = HashMap::new();

    for child in Boxes::new(body) {
        match &child.ty {
            b"pitm" => parsed.primary = parse_pitm(&child),
            b"iloc" => locations = parse_iloc(&child).unwrap_or_default(),
            b"iinf" => kinds = parse_iinf(&child).unwrap_or_default(),
            b"iref" => {
                parsed.alpha_edges = parse_iref(&child, b"auxl");
                parsed.premultiplied_edges = parse_iref(&child, b"prem");
            },
            b"idat" => {
                let Some(next) = parsed.idat.len().checked_add(child.payload.len()) else {
                    return None;
                };
                if next > MAX_IDAT {
                    return None;
                }
                parsed.idat.extend_from_slice(child.payload);
            },
            b"iprp" => {
                let Some(ipco) = find_box(child.payload, b"ipco") else {
                    continue;
                };
                container = Boxes::new(ipco.payload)
                    .take(MAX_PROPERTIES)
                    .map(|property| property_of(&property))
                    .collect();
                if let Some(ipma) = find_box(child.payload, b"ipma") {
                    associations = parse_ipma(&ipma).unwrap_or_default();
                }
            },
            _ => {},
        }
    }

    for (item_id, (construction, extents)) in locations {
        if parsed.items.len() >= MAX_ITEMS {
            break;
        }
        let item = parsed.items.entry(item_id).or_default();
        item.construction = construction;
        item.extents = extents;
        item.kind = kinds.get(&item_id).copied();
        // Property indexes are 1-based into `ipco`; a 0 index stands for the
        // master properties, which we do not model.
        if let Some(indexes) = associations.get(&item_id) {
            for index in indexes {
                if let Some(source) = container.get(*index) {
                    item.properties.absorb(source);
                }
            }
        }
    }
    Some(parsed)
}

fn parse_pitm(subject: &BoxRef<'_>) -> Option<u32> {
    let (version, mut body) = subject.fullbox()?;
    Some(if version == 0 {
        u32::from(body.u16()?)
    } else {
        body.u32()?
    })
}

fn parse_iinf(subject: &BoxRef<'_>) -> Option<HashMap<u32, [u8; 4]>> {
    let (version, mut body) = subject.fullbox()?;
    let entry_count = if version == 0 {
        u32::from(body.u16()?)
    } else {
        body.u32()?
    };
    if usize::try_from(entry_count).map_or(true, |count| count > MAX_ITEMS) {
        return None;
    }
    // The entries fill the rest of the box, and `Boxes` stops at a bad size.
    let remainder = body.buf.get(body.pos..)?;
    let mut kinds = HashMap::new();
    for entry in Boxes::new(remainder) {
        if &entry.ty != b"infe" {
            continue;
        }
        let (entry_version, mut inner) = entry.fullbox()?;
        // Only version 3 widens `item_ID`; version 2, which is what AVIF writers
        // emit, keeps it at sixteen bits.
        let item_id = if entry_version < 3 {
            u32::from(inner.u16()?)
        } else {
            inner.u32()?
        };
        // `item_protection_index` precedes the four-character `item_type`, which
        // version 0 does not have at all.
        inner.u16()?;
        if entry_version == 0 {
            continue;
        }
        if let Some(kind) = inner.read(4) {
            let mut fourcc = [0u8; 4];
            fourcc.copy_from_slice(kind);
            kinds.insert(item_id, fourcc);
        }
    }
    Some(kinds)
}

fn parse_iloc(subject: &BoxRef<'_>) -> Option<HashMap<u32, (u8, Vec<(u64, u64)>)>> {
    let (version, mut body) = subject.fullbox()?;
    let sizes = body.u8()?;
    let offset_size = sizes >> 4;
    let length_size = sizes & 0x0F;
    let sizes = body.u8()?;
    let base_offset_size = sizes >> 4;
    // The extent index nibble is reserved, and always zero, in version 0.
    let index_size = sizes & 0x0F;
    let item_count = if version < 2 {
        u32::from(body.u16()?)
    } else {
        body.u32()?
    };
    if usize::try_from(item_count).map_or(true, |count| count > MAX_ITEMS) {
        return None;
    }
    // The rule at the top of the file: an entry has to be paid for by the bytes
    // of this box. `Cursor::wide` reads nothing for a zero width, so with all
    // three widths zero an extent is free to declare and a box of a few bytes
    // could name thousands of them.
    if usize::from(offset_size) + usize::from(length_size) + usize::from(index_size) == 0 {
        return None;
    }

    let mut items = HashMap::new();
    let mut declared = 0usize;
    for _ in 0..item_count {
        let item_id = if version < 2 {
            u32::from(body.u16()?)
        } else {
            body.u32()?
        };
        // Version 0 has sixteen reserved bits where the later versions pack
        // `data_reference_index` and `construction_method`, and means a plain
        // file offset.
        let method = if version == 0 {
            body.u16()?;
            0
        } else if version == 1 {
            u8::try_from(body.u16()? & 0x03).ok()?
        } else {
            u8::try_from(body.u16()? & 0x0F).ok()?
        };
        let base = body.wide(base_offset_size)?;
        let extent_count = body.u16()?;
        if u32::from(extent_count) > MAX_EXTENTS {
            return None;
        }
        declared = declared
            .checked_add(usize::from(extent_count))
            .filter(|total| *total <= MAX_ILOC_EXTENTS)?;
        let mut extents = Vec::new();
        for _ in 0..extent_count {
            if index_size > 0 {
                body.wide(index_size)?;
            }
            let offset = base.checked_add(body.wide(offset_size)?)?;
            extents.push((offset, body.wide(length_size)?));
        }
        items.insert(item_id, (method, extents));
    }
    Some(items)
}

fn parse_ipma(subject: &BoxRef<'_>) -> Option<HashMap<u32, Vec<usize>>> {
    let (version, mut body) = subject.fullbox()?;
    // `ipma` bit 0 of its twenty-four flag bits, which live in the three bytes
    // after the version, widens each property association from 7 to 15 bits.
    let flags = subject.payload.get(3).copied().unwrap_or(0);
    let entry_count = body.u32()?;
    if usize::try_from(entry_count).map_or(true, |count| count > MAX_ITEMS) {
        return None;
    }
    let mut associations = HashMap::new();
    for _ in 0..entry_count {
        let item_id = if version == 0 {
            u32::from(body.u16()?)
        } else {
            body.u32()?
        };
        let count = body.u8()?;
        let mut indexes = Vec::new();
        for _ in 0..count {
            let raw = if flags & 1 == 1 {
                body.u16()? & 0x7FFF
            } else {
                u16::from(body.u8()?) & 0x7F
            };
            // Index 0 is the master-property slot, which we do not model.
            indexes.push(if raw == 0 {
                usize::MAX
            } else {
                usize::from(raw) - 1
            });
        }
        associations.insert(item_id, indexes);
    }
    Some(associations)
}

/// Collect `(from, to)` pairs for every `wanted` reference inside `iref`.
///
/// `iref` is a fullbox whose children are fullboxes too; version 1 widens their
/// item ids from 16 to 32 bits.
fn parse_iref(subject: &BoxRef<'_>, wanted: &[u8; 4]) -> Vec<(u32, u32)> {
    let Some((version, _)) = subject.fullbox() else {
        return Vec::new();
    };
    let body = match subject.payload.get(4..) {
        Some(body) => body,
        None => return Vec::new(),
    };
    let mut edges = Vec::new();
    for reference in Boxes::new(body) {
        if &reference.ty != wanted {
            continue;
        }
        let Some((_, mut inner)) = reference.fullbox() else {
            continue;
        };
        let from = if version == 0 {
            match inner.u16() {
                Some(from) => u32::from(from),
                None => continue,
            }
        } else {
            match inner.u32() {
                Some(from) => from,
                None => continue,
            }
        };
        let count = match inner.u16() {
            Some(count) => count,
            None => continue,
        };
        for _ in 0..count {
            let to = if version == 0 {
                match inner.u16() {
                    Some(to) => u32::from(to),
                    None => break,
                }
            } else {
                match inner.u32() {
                    Some(to) => to,
                    None => break,
                }
            };
            edges.push((from, to));
        }
    }
    edges
}

/// Copy the bytes an item's extents point at, from the file (method 0) or the
/// concatenated `idat` payloads (method 1).
fn resolve_extents(data: &[u8], meta: &Meta, item: &Item) -> Option<Vec<u8>> {
    let base = match item.construction {
        0 => data,
        1 => &meta.idat,
        // Method 2 points at an external URI, which we never fetch.
        _ => return None,
    };
    if item.extents.is_empty() || item.extents.len() > MAX_EXTENTS as usize {
        return None;
    }
    // The rule at the top of the file: an item's payload is stored once in its
    // container, so its extents together name at most `base.len()` bytes, and no
    // extent may reach past the container either. Total the lengths and refuse
    // before reserving, so a file that repeats one range costs arithmetic here
    // rather than a copy of every repeat.
    let mut total = 0usize;
    for (offset, length) in &item.extents {
        let start = usize::try_from(*offset).ok()?;
        let length = usize::try_from(*length).ok()?;
        let Some(end) = start.checked_add(length) else {
            return None;
        };
        if end > base.len() {
            return None;
        }
        total = total.checked_add(length).filter(|sum| *sum <= base.len())?;
    }
    let mut out = Vec::with_capacity(total);
    for (offset, length) in &item.extents {
        let start = usize::try_from(*offset).ok()?;
        let length = usize::try_from(*length).ok()?;
        out.extend_from_slice(base.get(start..start.checked_add(length)?)?);
    }
    (!out.is_empty()).then_some(out)
}

/// The items connected to `primary` as its auxiliary alpha image.
fn alpha_items(meta: &Meta, primary: u32) -> Vec<u32> {
    let mut candidates = Vec::new();
    for (from, to) in &meta.alpha_edges {
        let other = if *to == primary {
            *from
        } else if *from == primary {
            *to
        } else {
            continue;
        };
        if let Some(item) = meta.items.get(&other) {
            if item.properties.alpha || item.kind == Some(*b"auxl") {
                candidates.push(other);
            }
        }
    }
    if candidates.is_empty() {
        // Some encoders omit `iref`, leaving `auxC` as the only hint.
        candidates = meta
            .items
            .iter()
            .filter(|(id, item)| {
                **id != primary && (item.properties.alpha || item.kind == Some(*b"auxl"))
            })
            .map(|(id, _)| *id)
            .collect();
    }
    candidates
}

fn still_image(data: &[u8], meta: &Meta) -> Result<Avif, &'static str> {
    let primary = meta.primary.ok_or("AVIF has no primary item")?;
    let item = meta
        .items
        .get(&primary)
        .ok_or("AVIF primary item has no location")?;
    // A grid or an overlay is several OBU payloads to stitch together, which we
    // do not do; failing here is better than showing only the first tile.
    if item.kind == Some(*b"grid") || item.kind == Some(*b"iovl") {
        return Err("gridded AVIF is not supported");
    }
    if item.kind != Some(*b"av01") {
        return Err("AVIF primary item is not an AV1 image");
    }
    if item.properties.transformed {
        return Err("rotated or mirrored AVIF is not supported");
    }

    // The container has already named the size, so the output budget runs here,
    // before a single payload byte is copied.
    let (width, height) = item.properties.ispe.ok_or("AVIF has no image size")?;
    fits_output(width, height, 1)?;

    let color = resolve_extents(data, meta, item).ok_or("AVIF primary item is out of bounds")?;
    let mut alpha = None;
    let mut premultiplied = false;
    for candidate in alpha_items(meta, primary) {
        if let Some(other) = meta.items.get(&candidate) {
            if let Some(bytes) = resolve_extents(data, meta, other) {
                alpha = Some(bytes);
                premultiplied = meta
                    .premultiplied_edges
                    .iter()
                    .any(|(from, to)| *from == primary && *to == candidate);
                break;
            }
        }
    }

    Ok(Avif {
        width,
        height,
        alpha_is_premultiplied: premultiplied,
        frames: vec![AvifFrame {
            color,
            alpha,
            duration_ms: 0,
        }],
        matrix_coefficients: item.properties.matrix_coefficients,
        bit_depth: item.properties.bit_depth,
        full_range: item.properties.full_range,
    })
}

/// One track's sample table, flattened to the payload of each sample.
fn sample_offsets(stbl: &BoxRef<'_>) -> Option<Vec<(u64, u64)>> {
    let mut sizes: Vec<u64> = Vec::new();
    let mut chunk_offsets: Vec<u64> = Vec::new();
    let mut assignments: Vec<(u32, u32)> = Vec::new();

    for child in Boxes::new(stbl.payload) {
        match &child.ty {
            b"stsz" => {
                let (_, mut body) = child.fullbox()?;
                let uniform = body.u32()?;
                let count = body.u32()?;
                // With a uniform size the entries are pushed without reading a
                // byte each, so the list is capped by the constant rather than by
                // the box. What those bytes copy to is bounded in `materialize`.
                if usize::try_from(count).map_or(true, |count| count > MAX_SAMPLES) {
                    return None;
                }
                for _ in 0..count {
                    sizes.push(if uniform == 0 {
                        u64::from(body.u32()?)
                    } else {
                        u64::from(uniform)
                    });
                }
            },
            b"stco" | b"co64" => {
                let (_, mut body) = child.fullbox()?;
                let count = body.u32()?;
                if usize::try_from(count).map_or(true, |count| count > MAX_SAMPLES) {
                    return None;
                }
                for _ in 0..count {
                    chunk_offsets.push(if &child.ty == b"co64" {
                        body.u64()?
                    } else {
                        u64::from(body.u32()?)
                    });
                }
            },
            b"stsc" => {
                let (_, mut body) = child.fullbox()?;
                let count = body.u32()?;
                if usize::try_from(count).map_or(true, |count| count > MAX_SAMPLES) {
                    return None;
                }
                for _ in 0..count {
                    let first_chunk = body.u32()?;
                    let per_chunk = body.u32()?;
                    body.u32()?;
                    if per_chunk == 0 {
                        return None;
                    }
                    assignments.push((first_chunk, per_chunk));
                }
            },
            _ => {},
        }
    }

    if sizes.is_empty() || chunk_offsets.is_empty() {
        return None;
    }

    // Chunks hold consecutive samples, and `stsc` says how many each holds from
    // its `first_chunk` until the next entry supersedes it.
    let mut offsets = Vec::new();
    let mut next = 0usize;
    for (index, start) in chunk_offsets.iter().enumerate() {
        let chunk = index as u32 + 1;
        let per_chunk = assignments
            .iter()
            .filter(|(first, _)| *first <= chunk)
            .map(|(_, count)| *count)
            .last()
            .unwrap_or(1);
        let count = (per_chunk as usize).min(sizes.len() - next);
        // Samples within a chunk follow one another, so the run advances by each
        // sample's own size.
        let mut cursor = *start;
        for _ in 0..count {
            let size = sizes.get(next).copied()?;
            offsets.push((cursor, size));
            cursor = cursor.checked_add(size)?;
            next += 1;
        }
        if next >= sizes.len() {
            break;
        }
    }
    Some(offsets)
}

/// Per-sample display duration in milliseconds, from `stts` and `mdhd`.
///
/// `samples` is the number of samples the track has, which the caller took from
/// `stsz`. One duration per sample is all any consumer can index, so the list
/// never has to be longer than that, whatever `stts` claims.
fn sample_durations(stbl: &BoxRef<'_>, timescale: u32, samples: usize) -> Vec<u32> {
    let mut durations = Vec::new();
    let limit = samples.min(MAX_SAMPLES);
    let Some(stts) = find_box(stbl.payload, b"stts") else {
        return durations;
    };
    let Some((_, mut body)) = stts.fullbox() else {
        return durations;
    };
    let Some(count) = body.u32() else {
        return durations;
    };
    if usize::try_from(count).map_or(true, |count| count > MAX_SAMPLES) {
        return durations;
    }
    for _ in 0..count {
        let (Some(repeat), Some(delta)) = (body.u32(), body.u32()) else {
            break;
        };
        // The rule at the top of the file: `repeat` is a count read from the file,
        // and it counts samples that are bounded twice over -- by the `stsz` entries
        // `sample_offsets` accepted and by `MAX_SAMPLES` -- so the list stops at
        // `limit`. The clamp is applied before the resize, and the timescale below
        // only picks the value stored, never how many entries there are.
        if durations.len() >= limit {
            break;
        }
        let add = (repeat as usize).min(limit - durations.len());
        if timescale == 0 {
            // Without a usable `mdhd` the ticks cannot become milliseconds, but
            // the same number of frames is still being described.
            durations.resize(durations.len() + add, 0);
            continue;
        }
        // Rounding down would turn a sub-millisecond frame into a zero delay, so
        // a nonzero delta always yields at least 1 ms.
        let ms = (u64::from(delta) * 1000 / u64::from(timescale)).max(u64::from(delta > 0));
        let ms = ms.min(u32::MAX as u64) as u32;
        durations.resize(durations.len() + add, ms);
    }
    durations
}

/// Where the configuration boxes inside an `av01` sample entry begin.
///
/// ISO/IEC 14496-12 gives a `VisualSampleEntry` 76 bytes of fixed fields, but
/// encoders such as ffmpeg write two more before `av1C`, so the start is found
/// by looking for a known box rather than trusting one constant.
fn sample_entry_children(payload: &[u8]) -> Option<&[u8]> {
    const KNOWN: [&[u8]; 6] = [b"av1C", b"colr", b"pixi", b"ispe", b"clap", b"pasp"];
    for offset in 76..=80 {
        let rest = payload.get(offset..)?;
        let size = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        if size >= 8 && size <= rest.len() && KNOWN.contains(&rest.get(4..8)?) {
            return Some(rest);
        }
    }
    None
}

struct Track {
    id: u32,
    alpha_of: Option<u32>,
    width: u32,
    height: u32,
    properties: PropSet,
    samples: Vec<(u64, u64)>,
    durations: Vec<u32>,
}

fn read_track(trak: &BoxRef<'_>) -> Option<Track> {
    let mut id = 0;
    let mut alpha_of = None;
    let mut timescale = 0;
    let mut width = 0;
    let mut height = 0;
    let mut properties = PropSet::default();
    let mut stbl = None;

    for child in Boxes::new(trak.payload) {
        match &child.ty {
            b"tkhd" => {
                let (version, mut body) = child.fullbox()?;
                // Creation and modification times are 32-bit in version 0.
                let span = if version == 0 { 4 } else { 8 };
                body.skip(span * 2)?;
                id = body.u32()?;
            },
            b"tref" => {
                for reference in Boxes::new(child.payload) {
                    if &reference.ty == b"auxl" {
                        // A reference box is a fullbox holding track ids.
                        alpha_of = reference.fullbox().and_then(|(_, mut body)| body.u32());
                    }
                }
            },
            b"mdia" => {
                if let Some(mdhd) = find_box(child.payload, b"mdhd") {
                    let (version, mut body) = mdhd.fullbox().unwrap_or((0, Cursor::new(&[])));
                    let span = if version == 0 { 4 } else { 8 };
                    timescale = body.skip(span * 2).and_then(|()| body.u32()).unwrap_or(0);
                }
                let stbl_box = find_box(child.payload, b"minf")
                    .and_then(|minf| find_box(minf.payload, b"stbl"));
                if let Some(found) = stbl_box {
                    // A sample entry carries `av1C`, `pixi` and `colr` inline, so
                    // read the same vocabulary from inside it.
                    if let Some(stsd) = find_box(found.payload, b"stsd") {
                        if let Some((_, mut body)) = stsd.fullbox() {
                            let _ = body.u32();
                            if let Some(entry) =
                                Boxes::new(body.buf.get(body.pos..).unwrap_or(&[])).next()
                            {
                                if &entry.ty == b"av01" {
                                    if let Some(children) = sample_entry_children(entry.payload) {
                                        properties = PropSet::from_containers(children);
                                    }
                                }
                            }
                        }
                    }
                    stbl = Some(found);
                }
            },
            _ => {},
        }
    }

    let stbl = stbl?;
    let samples = sample_offsets(&stbl)?;
    // `tkhd` width and height are 16.16 fixed-point and sit in the last 8 bytes.
    if let Some(tkhd) = find_box(trak.payload, b"tkhd") {
        let tail = tkhd.payload.get(tkhd.payload.len().saturating_sub(8)..)?;
        if tail.len() == 8 {
            let w = u32::from_be_bytes([tail[0], tail[1], tail[2], tail[3]]) >> 16;
            let h = u32::from_be_bytes([tail[4], tail[5], tail[6], tail[7]]) >> 16;
            if w > 0 && h > 0 {
                width = w;
                height = h;
            }
        }
    }
    let durations = sample_durations(&stbl, timescale, samples.len());
    Some(Track {
        id,
        alpha_of,
        width,
        height,
        properties,
        samples,
        durations,
    })
}

/// Slice every sample out of the file, dropping the track if any run is bad.
fn materialize(data: &[u8], track: &Track) -> Option<Vec<Vec<u8>>> {
    if track.samples.len() > MAX_SAMPLES {
        return None;
    }
    // The rule at the top of the file: the samples of a track are its media data,
    // stored once in the file, so together they name at most `data.len()` bytes.
    // The total is kept across the loop and the track is refused before the copy
    // that would cross it.
    let mut out = Vec::with_capacity(track.samples.len());
    let mut total = 0usize;
    for (start, length) in &track.samples {
        let start = usize::try_from(*start).ok()?;
        let length = usize::try_from(*length).ok()?;
        let end = start.checked_add(length)?;
        if end > data.len() {
            return None;
        }
        total = total.checked_add(length).filter(|sum| *sum <= data.len())?;
        out.push(data.get(start..end)?.to_vec());
    }
    Some(out)
}

fn sequence(data: &[u8], moov: &BoxRef<'_>) -> Result<Avif, &'static str> {
    // Fragmented sequences keep their samples in `moof`, which we do not read.
    if find_box(moov.payload, b"mvex").is_some() {
        return Err("fragmented AVIF is not supported");
    }
    let mut video_tracks: Vec<Track> = Vec::new();
    let mut alpha_tracks: Vec<Track> = Vec::new();
    // The rule at the top of the file, on the count of tracks: each one brings a
    // sample table of up to `MAX_SAMPLES` entries, so the tracks themselves are
    // capped or the two multiply with the number of `trak` boxes in the file.
    for trak in Boxes::new(moov.payload)
        .filter(|child| &child.ty == b"trak")
        .take(MAX_TRACKS)
    {
        match read_track(&trak) {
            // A track that references another one is the auxiliary alpha image;
            // the rest compete to be the color track.
            Some(track) if track.alpha_of.is_some() => alpha_tracks.push(track),
            Some(track) => video_tracks.push(track),
            None => {},
        }
    }

    let video = video_tracks
        .iter()
        .find(|track| track.width > 0)
        .ok_or("AVIF sequence has no video track")?;
    // The container has already named the size and the sample count, so the
    // output budget runs here, before the payloads are copied. The frames this
    // function builds are one per sample of the color track.
    fits_output(video.width, video.height, video.samples.len())?;
    let color = materialize(data, video).ok_or("AVIF sequence sample is out of bounds")?;
    if color.is_empty() {
        return Err("AVIF sequence has no samples");
    }

    let mut alpha = alpha_tracks
        .iter()
        .find(|track| track.alpha_of == Some(video.id))
        .and_then(|track| materialize(data, track))
        .map(|planes| planes.into_iter());

    // The materialized buffers move into the frames; a second copy of every
    // sample would double what one file can hold.
    let frames = color
        .into_iter()
        .enumerate()
        .map(|(index, payload)| AvifFrame {
            color: payload,
            alpha: alpha.as_mut().and_then(|planes| planes.next()),
            duration_ms: video.durations.get(index).copied().unwrap_or(0),
        })
        .collect();

    Ok(Avif {
        width: video.width,
        height: video.height,
        frames,
        // A track's alpha is only linked by `tref`, which has no way to say the
        // color is multiplied by it.
        alpha_is_premultiplied: false,
        matrix_coefficients: video.properties.matrix_coefficients,
        bit_depth: video.properties.bit_depth,
        full_range: video.properties.full_range,
    })
}

/// Whether a declared picture size and frame count fit the RGBA8 budgets. The
/// pixels are the one thing a file cannot pay for with its own bytes, so this is
/// the budget that does not follow the rule at the top of the file, and it is
/// the reason `still_image` and `sequence` can check it as soon as the container
/// has named a size: a file that fails here must not have copied anything yet.
fn fits_output(width: u32, height: u32, frames: usize) -> Result<(), &'static str> {
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or("AVIF is too large")?;
    let still = pixels.checked_mul(4).ok_or("AVIF is too large")?;
    let total = still
        .checked_mul(frames as u64)
        .ok_or("AVIF is too large")?;
    if still > MAX_OUTPUT || total > MAX_SEQUENCE_OUTPUT {
        return Err("AVIF is too large");
    }
    Ok(())
}

/// Parse an AVIF container into the pictures it holds.
pub(crate) fn parse(data: &[u8]) -> Result<Avif, &'static str> {
    let avif = pictures(data)?;
    fits_output(avif.width, avif.height, avif.frames.len())?;
    Ok(avif)
}

fn pictures(data: &[u8]) -> Result<Avif, &'static str> {
    let ftyp = find_box(data, b"ftyp").ok_or("not an ISOBMFF file")?;
    let brand = ftyp.payload.get(..4).ok_or("ftyp has no brand")?;
    let animated = brand == b"avis";
    if brand != b"avif" && !animated {
        return Err("unrecognized AVIF brand");
    }

    // A sequence describes its pictures in `moov`; a still image in `meta`.
    if let Some(moov) = find_box(data, b"moov") {
        let still_usable = find_box(data, b"meta")
            .and_then(|meta| read_meta(&meta))
            .and_then(|meta| meta.primary)
            .is_some();
        if animated || !still_usable {
            return sequence(data, &moov);
        }
    }

    let meta = find_box(data, b"meta").ok_or("AVIF has no metadata")?;
    let meta = read_meta(&meta).ok_or("AVIF metadata is malformed")?;
    still_image(data, &meta)
}

// ---------------------------------------------------------------------------
// AV1 decoding
// ---------------------------------------------------------------------------

/// Every failure this module reports about a picture it cannot turn into pixels.
fn failed(reason: &'static str) -> ImageError {
    ImageError::Decoding(DecodingError::new(
        ImageFormatHint::Exact(ImageFormat::Avif),
        reason,
    ))
}

/// Turn a missing or short plane into an error instead of an out-of-range read.
fn bounded<T>(value: Option<T>) -> ImageResult<T> {
    value.ok_or_else(|| failed("AV1 planes are shorter than the picture claims"))
}

/// CICP matrix coefficients to the nearest matrix the `yuv` crate knows.
fn standard_matrix(coefficients: u32, height: u32) -> YuvStandardMatrix {
    match coefficients {
        1 => YuvStandardMatrix::Bt709,
        4 => YuvStandardMatrix::Fcc,
        5 | 6 => YuvStandardMatrix::Bt601,
        7 => YuvStandardMatrix::Smpte240,
        9 | 10 | 12 | 13 => YuvStandardMatrix::Bt2020,
        // Unspecified, or a matrix with no RGB equivalent here. Browsers pick by
        // height, which is the distinction AVIF itself does not record.
        _ if height < 576 => YuvStandardMatrix::Bt601,
        _ => YuvStandardMatrix::Bt709,
    }
}

/// One picture from rav1d, handed back to it when dropped.
struct Picture {
    inner: Dav1dPicture,
}

impl Picture {
    /// The coded size. A file may ask to display a smaller window of it.
    fn coded(&self) -> Option<(usize, usize)> {
        let width = usize::try_from(self.inner.p.w).ok()?;
        let height = usize::try_from(self.inner.p.h).ok()?;
        (width > 0 && height > 0).then_some((width, height))
    }

    fn bit_depth(&self) -> u32 {
        u32::try_from(self.inner.p.bpc).unwrap_or_default()
    }

    fn layout(&self) -> c_uint {
        self.inner.p.layout
    }

    fn sequence(&self) -> Option<&Dav1dSequenceHeader> {
        // SAFETY: the picture holds its own reference to the sequence header, so
        // it outlives every read through this pointer.
        self.inner.seq_hdr.map(|header| unsafe { header.as_ref() })
    }

    /// rav1d counts a stride in bytes at every bit depth, where the `yuv` crate
    /// counts it in samples.
    fn stride(&self, plane: usize, bit_depth: u32) -> Option<usize> {
        let bytes = usize::try_from(*self.inner.stride.get(plane)?).ok()?;
        Some(bytes / if bit_depth > 8 { 2 } else { 1 })
    }

    fn samples<T: Copy>(&self, plane: usize, rows: usize, stride: usize) -> Option<&[T]> {
        let start = self.inner.data.get(plane).copied().flatten()?.cast::<T>();
        let count = stride.checked_mul(rows)?;
        // SAFETY: rav1d allocated this plane as `rows` lines of `stride` samples,
        // and both come from the picture's own dimensions and strides, so the
        // window stays inside the allocation it made.
        Some(unsafe { slice::from_raw_parts(start.as_ptr(), count) })
    }
}

impl Drop for Picture {
    fn drop(&mut self) {
        // SAFETY: `inner` was written whole by `dav1d_get_picture`, is released
        // exactly once here and is not read again afterwards.
        unsafe { dav1d_picture_unref(Some(NonNull::from(&mut self.inner))) };
    }
}

/// A rav1d session. AVIF keeps alpha as a second AV1 sequence, so a file with
/// transparency runs two of these side by side.
struct Av1 {
    context: Option<Dav1dContext>,
    /// Pictures rav1d produced but nobody has claimed yet.
    ready: VecDeque<Picture>,
}

impl Av1 {
    fn open() -> ImageResult<Self> {
        // SAFETY: `dav1d_default_settings` writes a whole `Dav1dSettings` through
        // the pointer it is given, so the value stands initialized afterwards.
        let settings = unsafe {
            let mut raw = MaybeUninit::<Dav1dSettings>::uninit();
            dav1d_default_settings(NonNull::new_unchecked(raw.as_mut_ptr()));
            let mut settings = raw.assume_init();
            // Handing pictures out one at a time keeps a still image from holding a
            // whole decoded frame queue in memory, which is all an AVIF ever is.
            settings.max_frame_delay = 1;
            // Film grain synthesis needs the `grain` metadata item, which is not
            // parsed here, and AVIF switches it off unless that item says otherwise.
            settings.apply_grain = 0;
            settings.all_layers = 0;
            settings.output_invisible_frames = 0;
            settings.frame_size_limit = MAX_FRAME_PIXELS;
            // SAFETY: with no callback there is nothing for the logger to call.
            settings.logger = Dav1dLogger::new(None, None);
            settings
        };

        let mut context = None;
        // SAFETY: both pointers name writable storage of the right type, and
        // `dav1d_open` leaves `context` empty unless it reports success.
        let status = unsafe {
            dav1d_open(
                Some(NonNull::from(&mut context)),
                Some(NonNull::from(&settings)),
            )
        }
        .0;
        if status != 0 {
            return Err(failed("could not start the AV1 decoder"));
        }
        bounded(context).map(|context| Self {
            context: Some(context),
            ready: VecDeque::new(),
        })
    }

    /// Copy one access unit into a buffer rav1d owns and hand it over.
    fn send(&mut self, obus: &[u8]) -> c_int {
        let mut data = Dav1dData::default();
        // SAFETY: `data` is a live `Dav1dData` that the call may replace with a
        // buffer it allocated, and a null return means it allocated nothing.
        let into = unsafe { dav1d_data_create(Some(NonNull::from(&mut data)), obus.len()) };
        if into.is_null() {
            return -1;
        }
        // SAFETY: `dav1d_data_create` just returned room for `obus.len()` bytes.
        unsafe { ptr::copy_nonoverlapping(obus.as_ptr(), into, obus.len()) };
        // SAFETY: `data` holds the buffer created above, which `dav1d_send_data`
        // reads and then writes back empty once it has taken ownership.
        let status =
            unsafe { dav1d_send_data(self.context.clone(), Some(NonNull::from(&mut data))) }.0;
        if status != 0 && data.data.is_some() {
            // The decoder kept its distance from this buffer, so it is still ours
            // to give back.
            // SAFETY: `data` holds the buffer `dav1d_data_create` allocated.
            unsafe { dav1d_data_unref(Some(NonNull::from(&mut data))) };
        }
        status
    }

    fn receive(&mut self) -> Option<Picture> {
        let mut picture = Dav1dPicture::default();
        // SAFETY: `picture` is writable storage that the call overwrites whole,
        // whether or not it reports a picture.
        let status =
            unsafe { dav1d_get_picture(self.context.clone(), Some(NonNull::from(&mut picture))) }.0;
        if status != 0 {
            return None;
        }
        Some(Picture { inner: picture })
    }

    /// Feed one access unit and take the picture it completes.
    fn picture(&mut self, obus: &[u8]) -> Option<Picture> {
        let mut status = self.send(obus);
        if status == -libc::EAGAIN {
            // The unit before this one is still held; taking the picture it
            // produced is what makes room.
            let picture = self.receive()?;
            self.ready.push_back(picture);
            status = self.send(obus);
        }
        if status != 0 {
            return None;
        }
        if self.ready.is_empty() {
            let picture = self.receive()?;
            self.ready.push_back(picture);
        }
        self.ready.pop_front()
    }
}

impl Drop for Av1 {
    fn drop(&mut self) {
        // Pictures reference the context, so they have to go first.
        self.ready.clear();
        let mut context = self.context.take();
        // SAFETY: `context` holds nothing but the value `dav1d_open` wrote, which
        // is exactly what `dav1d_close` takes back and releases.
        unsafe { dav1d_close(Some(NonNull::from(&mut context))) };
    }
}

/// Pack a plane into a tight buffer of the window the file declares.
fn crop<T: Copy>(plane: &[T], stride: usize, width: usize, height: usize) -> Option<Vec<T>> {
    let mut out = Vec::with_capacity(width.checked_mul(height)?);
    for row in 0..height {
        let start = row.checked_mul(stride)?;
        out.extend_from_slice(plane.get(start..start.checked_add(width)?)?);
    }
    Some(out)
}

/// Reduce a monochrome picture to 8-bit samples, which is what an alpha plane is
/// and what a greyscale AVIF has to become before it can be RGBA.
fn grey8(picture: &Picture, width: usize, height: usize, full_range: bool) -> Option<Vec<u8>> {
    let (coded_w, coded_h) = picture.coded()?;
    let width = width.min(coded_w);
    let height = height.min(coded_h);
    let bit_depth = picture.bit_depth();
    if width == 0 || height == 0 || !matches!(bit_depth, 8 | 10 | 12) {
        return None;
    }
    let stride = picture.stride(0, bit_depth)?;
    let mut out = if bit_depth == 8 {
        crop(
            picture.samples::<u8>(0, height, stride)?,
            stride,
            width,
            height,
        )?
    } else {
        let shift = bit_depth - 8;
        crop(
            picture.samples::<u16>(0, height, stride)?,
            stride,
            width,
            height,
        )?
        .into_iter()
        .map(|sample| (sample >> shift) as u8)
        .collect()
    };
    if !full_range {
        // Limited range luma only uses the 16..=235 part of its steps.
        for sample in &mut out {
            let steps = u32::from(*sample).saturating_sub(16);
            *sample = ((steps * 255 + 109) / 219).min(255) as u8;
        }
    }
    Some(out)
}

/// Turn one decoded picture into the RGBA8 window the file declares.
///
/// The alpha plane is copied into the fourth channel as it stands. Whether the
/// color has to be multiplied by it is the file's `prem` choice, which
/// [`crate::decoding`] applies on top of what is returned here.
fn composite(
    picture: &Picture,
    alpha: Option<&[u8]>,
    width: usize,
    height: usize,
    range: YuvRange,
    matrix: YuvStandardMatrix,
) -> ImageResult<Vec<u8>> {
    let (picture_w, picture_h) = bounded(picture.coded())?;
    let coded_w = width.min(picture_w);
    let coded_h = height.min(picture_h);
    let bit_depth = picture.bit_depth();
    if coded_w == 0 || coded_h == 0 || !matches!(bit_depth, 8 | 10 | 12) {
        return Err(failed("the AV1 picture has nothing to show"));
    }
    let layout = picture.layout();
    let out_len = coded_w
        .checked_mul(coded_h)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| failed("the AV1 picture is too large"))?;
    let mut out = vec![0u8; out_len];
    let rgba_stride =
        u32::try_from(coded_w * 4).map_err(|_| failed("the AV1 picture is too large"))?;

    if layout == DAV1D_PIXEL_LAYOUT_I400 {
        let grey = bounded(grey8(
            picture,
            coded_w,
            coded_h,
            matches!(range, YuvRange::Full),
        ))?;
        for (pixel, sample) in out.chunks_exact_mut(4).zip(&grey) {
            pixel[0] = *sample;
            pixel[1] = *sample;
            pixel[2] = *sample;
            pixel[3] = 255;
        }
    } else {
        let (sub_x, sub_y) = match layout {
            DAV1D_PIXEL_LAYOUT_I420 => (2, 2),
            DAV1D_PIXEL_LAYOUT_I422 => (2, 1),
            DAV1D_PIXEL_LAYOUT_I444 => (1, 1),
            _ => return Err(failed("the AV1 picture has an unknown pixel layout")),
        };
        let chroma_w = coded_w.div_ceil(sub_x);
        let chroma_h = coded_h.div_ceil(sub_y);
        let y_stride = bounded(picture.stride(0, bit_depth))?;
        let c_stride = bounded(picture.stride(1, bit_depth))?;
        let converted = if bit_depth == 8 {
            let y = bounded(
                picture
                    .samples::<u8>(0, coded_h, y_stride)
                    .and_then(|plane| crop(plane, y_stride, coded_w, coded_h)),
            )?;
            let u = bounded(
                picture
                    .samples::<u8>(1, chroma_h, c_stride)
                    .and_then(|plane| crop(plane, c_stride, chroma_w, chroma_h)),
            )?;
            let v = bounded(
                picture
                    .samples::<u8>(2, chroma_h, c_stride)
                    .and_then(|plane| crop(plane, c_stride, chroma_w, chroma_h)),
            )?;
            let planar = YuvPlanarImage {
                y_plane: &y,
                y_stride: u32::try_from(coded_w).unwrap_or(u32::MAX),
                u_plane: &u,
                u_stride: u32::try_from(chroma_w).unwrap_or(u32::MAX),
                v_plane: &v,
                v_stride: u32::try_from(chroma_w).unwrap_or(u32::MAX),
                width: u32::try_from(coded_w).unwrap_or(u32::MAX),
                height: u32::try_from(coded_h).unwrap_or(u32::MAX),
            };
            match layout {
                DAV1D_PIXEL_LAYOUT_I420 => {
                    yuv::yuv420_to_rgba(&planar, &mut out, rgba_stride, range, matrix)
                },
                DAV1D_PIXEL_LAYOUT_I422 => {
                    yuv::yuv422_to_rgba(&planar, &mut out, rgba_stride, range, matrix)
                },
                _ => yuv::yuv444_to_rgba(&planar, &mut out, rgba_stride, range, matrix),
            }
        } else {
            let y = bounded(
                picture
                    .samples::<u16>(0, coded_h, y_stride)
                    .and_then(|plane| crop(plane, y_stride, coded_w, coded_h)),
            )?;
            let u = bounded(
                picture
                    .samples::<u16>(1, chroma_h, c_stride)
                    .and_then(|plane| crop(plane, c_stride, chroma_w, chroma_h)),
            )?;
            let v = bounded(
                picture
                    .samples::<u16>(2, chroma_h, c_stride)
                    .and_then(|plane| crop(plane, c_stride, chroma_w, chroma_h)),
            )?;
            let planar = YuvPlanarImage {
                y_plane: &y,
                y_stride: u32::try_from(coded_w).unwrap_or(u32::MAX),
                u_plane: &u,
                u_stride: u32::try_from(chroma_w).unwrap_or(u32::MAX),
                v_plane: &v,
                v_stride: u32::try_from(chroma_w).unwrap_or(u32::MAX),
                width: u32::try_from(coded_w).unwrap_or(u32::MAX),
                height: u32::try_from(coded_h).unwrap_or(u32::MAX),
            };
            match (bit_depth, layout) {
                (10, DAV1D_PIXEL_LAYOUT_I420) => {
                    yuv::i010_to_rgba(&planar, &mut out, rgba_stride, range, matrix)
                },
                (10, DAV1D_PIXEL_LAYOUT_I422) => {
                    yuv::i210_to_rgba(&planar, &mut out, rgba_stride, range, matrix)
                },
                (10, _) => yuv::i410_to_rgba(&planar, &mut out, rgba_stride, range, matrix),
                (12, DAV1D_PIXEL_LAYOUT_I420) => {
                    yuv::i012_to_rgba(&planar, &mut out, rgba_stride, range, matrix)
                },
                (12, DAV1D_PIXEL_LAYOUT_I422) => {
                    yuv::i212_to_rgba(&planar, &mut out, rgba_stride, range, matrix)
                },
                _ => yuv::i412_to_rgba(&planar, &mut out, rgba_stride, range, matrix),
            }
        };
        converted.map_err(|_| failed("the AV1 picture could not be converted to RGBA"))?;
    }

    if let Some(alpha) = alpha {
        for (pixel, sample) in out.chunks_exact_mut(4).zip(alpha) {
            pixel[3] = *sample;
        }
    }
    Ok(out)
}

/// The AVIF decoder as `image` sees it. The rav1d sessions live here rather than
/// in one call because a sequence predicts later frames on earlier ones.
pub(crate) struct AvifDecoder {
    avif: Avif,
    next: usize,
    color: Av1,
    alpha: Option<Av1>,
}

impl AvifDecoder {
    pub(crate) fn new(buffer: &[u8]) -> ImageResult<Self> {
        let avif = parse(buffer).map_err(failed)?;
        let color = Av1::open()?;
        let alpha = if avif.has_alpha() {
            Some(Av1::open()?)
        } else {
            None
        };
        Ok(Self {
            avif,
            next: 0,
            color,
            alpha,
        })
    }

    pub(crate) fn is_animated(&self) -> bool {
        self.avif.is_animated()
    }

    /// Whether `decoding` still has to multiply the color by its alpha.
    pub(crate) fn alpha_is_associated(&self) -> bool {
        self.avif.alpha_is_premultiplied
    }

    /// Decode frame `index` into RGBA8.
    fn frame(&mut self, index: usize) -> ImageResult<Vec<u8>> {
        let frame = self
            .avif
            .frames
            .get(index)
            .ok_or_else(|| failed("there is no such frame in this AVIF"))?;
        let width = usize::try_from(self.avif.width).unwrap_or(0);
        let height = usize::try_from(self.avif.height).unwrap_or(0);
        if width == 0 || height == 0 {
            return Err(failed("this AVIF declares no size"));
        }
        let matrix_hint = self.avif.matrix_coefficients;
        let range_hint = self.avif.full_range;

        let color = bounded(self.color.picture(&frame.color))?;
        let alpha_picture = match (&mut self.alpha, &frame.alpha) {
            (Some(session), Some(obus)) => session.picture(obus),
            _ => None,
        };

        // The AV1 sequence header states the color it was coded with, which wins
        // over the container's copy of the same numbers.
        let header = color.sequence();
        let coefficients = match header.map(|header| header.mtrx as u32) {
            Some(value) if value != DAV1D_MC_UNKNOWN => value,
            _ => u32::from(matrix_hint.unwrap_or(0)),
        };
        let full_range = match header.map(|header| header.color_range) {
            Some(1) => true,
            Some(0) => false,
            _ => range_hint.unwrap_or(false),
        };
        let range = if full_range {
            YuvRange::Full
        } else {
            YuvRange::Limited
        };
        let matrix = standard_matrix(coefficients, self.avif.height);

        let alpha = match &alpha_picture {
            Some(picture) => Some(bounded(grey8(picture, width, height, true))?),
            None => None,
        };
        composite(&color, alpha.as_deref(), width, height, range, matrix)
    }
}

impl ImageDecoder for AvifDecoder {
    fn dimensions(&self) -> (u32, u32) {
        (self.avif.width, self.avif.height)
    }

    /// A frame without alpha is filled with 255, so the one color type covers
    /// both, and `decoding.rs` stores RGBA8 whatever the format was.
    fn color_type(&self) -> ColorType {
        ColorType::Rgba8
    }

    fn read_image(mut self, buf: &mut [u8]) -> ImageResult<()>
    where
        Self: Sized,
    {
        let index = self.next;
        let pixels = self.frame(index)?;
        if buf.len() < pixels.len() {
            return Err(failed("the AVIF output buffer is too small"));
        }
        buf[..pixels.len()].copy_from_slice(&pixels);
        self.next += 1;
        Ok(())
    }

    fn read_image_boxed(self: Box<Self>, buf: &mut [u8]) -> ImageResult<()> {
        (*self).read_image(buf)
    }
}

impl<'a> AnimationDecoder<'a> for AvifDecoder {
    fn into_frames(self) -> Frames<'a> {
        let mut decoder = self;
        let count = decoder.avif.frames.len();
        let (width, height) = decoder.dimensions();
        Frames::new(Box::new((0..count).map(move |index| {
            let duration = decoder.avif.frames[index].duration_ms;
            let pixels = decoder.frame(index)?;
            let buffer = bounded(RgbaImage::from_raw(width, height, pixels))?;
            Ok(Frame::from_parts(
                buffer,
                0,
                0,
                Delay::from_numer_denom_ms(duration, 1),
            ))
        })))
    }

    /// AVIF has no loop count box; a sequence plays again forever.
    fn loop_count(&self) -> LoopCount {
        LoopCount::Infinite
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CorsStatus;
    use crate::Repeat;
    use crate::decoding::DefaultImageDecoder;
    use crate::decoding::ServoImageDecoder;
    use crate::load_from_memory;

    const STILL: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/wpt/tests/images/green.avif"
    ));
    const SEQUENCE: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/wpt/tests/images/animated-avif.avif"
    ));
    const DEEP: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/wpt/tests/webcodecs/four-colors-full-range-hlg-422-12bpc.avif"
    ));
    const ALPHA: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/wpt/tests/html/canvas/element/manual/wide-gamut-canvas/resources/pattern-srgb-transparent.avif"
    ));

    /// An ISOBMFF box: a size covering itself, a four-character type, a payload.
    fn box_of(ty: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = u32::try_from(payload.len() + 8)
            .expect("a test box is not that large")
            .to_be_bytes()
            .to_vec();
        out.extend_from_slice(ty);
        out.extend_from_slice(payload);
        out
    }

    /// A fullbox adds a version byte and three flag bytes before its body.
    fn fullbox(ty: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
        let mut payload = vec![version];
        payload.extend_from_slice(&flags.to_be_bytes()[1..]);
        payload.extend_from_slice(body);
        box_of(ty, &payload)
    }

    fn words(values: &[u32]) -> Vec<u8> {
        let mut out = Vec::new();
        for value in values {
            out.extend_from_slice(&value.to_be_bytes());
        }
        out
    }

    fn shorts(values: &[u16]) -> Vec<u8> {
        let mut out = Vec::new();
        for value in values {
            out.extend_from_slice(&value.to_be_bytes());
        }
        out
    }

    /// `colr` holding an `nclx` CICP triple.
    fn nclx(primaries: u16, transfer: u16, matrix: u16, full_range: bool) -> Vec<u8> {
        let bits = u8::from(full_range) << 7;
        let body = [
            &b"nclx"[..],
            &[0, 0, 0, 0],
            &primaries.to_be_bytes(),
            &transfer.to_be_bytes(),
            &matrix.to_be_bytes(),
            &[bits],
        ]
        .concat();
        box_of(b"colr", &body)
    }

    /// View a serialized box the way the parsers receive it.
    fn reference(box_: &[u8]) -> BoxRef<'_> {
        BoxRef {
            ty: box_[4..8].try_into().unwrap(),
            payload: &box_[8..],
        }
    }

    /// Where a box begins: size, then type, then a payload which for a fullbox
    /// spends another four bytes on a version and flags.
    fn box_at(data: &[u8], ty: &[u8; 4]) -> usize {
        let at = data
            .windows(4)
            .position(|candidate| candidate == ty)
            .expect("the fixture holds the box");
        at - 4
    }

    #[test]
    fn iloc_version_zero_addresses_the_file() {
        // The first header byte packs `offset_size` and `length_size`, the second
        // `base_offset_size` and `index_size`. Version 0 zeroes the last two, so
        // its extents address the file directly.
        let body = [
            &[0x44, 0x00][..],
            &shorts(&[1, 1, 0, 1]),
            &words(&[289, 31]),
        ]
        .concat();
        let iloc = fullbox(b"iloc", 0, 0, &body);
        assert_eq!(
            parse_iloc(&reference(&iloc)).unwrap().get(&1),
            Some(&(0, vec![(289, 31)]))
        );
    }

    #[test]
    fn iloc_version_one_adds_a_construction_method() {
        // Version 1 spends sixteen bits on `data_reference_index`, of which the
        // low two are `construction_method`, and carries a base offset ahead of
        // the extent count.
        let body = [
            &[0x04, 0x40][..],
            &shorts(&[1, 7, 2]),
            &words(&[16]),
            &shorts(&[2]),
            &words(&[4, 8]),
        ]
        .concat();
        let iloc = fullbox(b"iloc", 1, 0, &body);
        assert_eq!(
            parse_iloc(&reference(&iloc)).unwrap().get(&7),
            Some(&(2, vec![(16, 4), (16, 8)]))
        );
    }

    #[test]
    fn iloc_refuses_counts_it_cannot_afford() {
        let body = [&[0x44, 0x00][..], &shorts(&[0xFFFF])[..]].concat();
        let iloc = fullbox(b"iloc", 0, 0, &body);
        assert!(parse_iloc(&reference(&iloc)).is_none());

        let body = [&[0x44, 0x00][..], &shorts(&[1, 1, 0, 0xFFFF])[..]].concat();
        let iloc = fullbox(b"iloc", 0, 0, &body);
        assert!(parse_iloc(&reference(&iloc)).is_none());
    }

    #[test]
    fn iloc_refuses_extents_it_cannot_pay_for() {
        // Every width is zero, so `Cursor::wide` consumes nothing and each extent
        // would arrive for free: the entry count alone would size the table.
        let body = [&[0x00, 0x00][..], &shorts(&[1, 1, 0, 4096])].concat();
        let iloc = fullbox(b"iloc", 0, 0, &body);
        assert!(parse_iloc(&reference(&iloc)).is_none());

        // Eight bytes per extent, so a box of 32 KiB can pay for 4097 of them by the
        // file-length rule alone. `resolve_extents` never takes more than
        // `MAX_EXTENTS` for the one item it needs, so the extra row earns nothing and
        // the whole box is refused instead of letting the item cap and the item count
        // multiply.
        let body = [
            &[0x44, 0x00][..],
            &shorts(&[1, 1, 0, MAX_EXTENTS as u16 + 1]),
            &words(&[0u32; 2 * 4096 + 2]),
        ]
        .concat();
        let iloc = fullbox(b"iloc", 0, 0, &body);
        assert!(parse_iloc(&reference(&iloc)).is_none());

        // The same table with one extent per item is read.
        let body = [
            &[0x44, 0x00][..],
            &shorts(&[2, 1, 0, 1]),
            &words(&[8, 4]),
            &shorts(&[2, 0, 1]),
            &words(&[12, 4]),
        ]
        .concat();
        let iloc = fullbox(b"iloc", 0, 0, &body);
        assert_eq!(
            parse_iloc(&reference(&iloc)).unwrap(),
            HashMap::from([
                (1u32, (0u8, vec![(8u64, 4u64)])),
                (2u32, (0u8, vec![(12u64, 4u64)])),
            ])
        );
    }

    #[test]
    fn iinf_reads_the_type_of_a_version_two_entry() {
        // Version 2 keeps `item_ID` at sixteen bits; only version 3 widens it.
        let infe = fullbox(
            b"infe",
            2,
            0,
            &[&shorts(&[3, 0])[..], b"av01", b"Color\0"].concat(),
        );
        let iinf = fullbox(b"iinf", 0, 0, &[&shorts(&[1])[..], &infe].concat());
        assert_eq!(
            parse_iinf(&reference(&iinf)).unwrap().get(&3),
            Some(&*b"av01")
        );

        let wide = fullbox(
            b"infe",
            3,
            0,
            &[&words(&[9])[..], &shorts(&[0])[..], b"auxl", b"A\0"].concat(),
        );
        let iinf = fullbox(b"iinf", 0, 0, &[&shorts(&[1])[..], &wide].concat());
        assert_eq!(
            parse_iinf(&reference(&iinf)).unwrap().get(&9),
            Some(&*b"auxl")
        );
    }

    #[test]
    fn ipma_maps_items_to_one_based_property_indexes() {
        // With flag bit 0 set, each association is sixteen bits whose top bit
        // only says that the property is essential.
        let body = [
            &words(&[2])[..],
            &shorts(&[5])[..],
            &[2],
            &shorts(&[1, 0x8003])[..],
            &shorts(&[6])[..],
            &[1],
            &shorts(&[2])[..],
        ]
        .concat();
        let associations = parse_ipma(&reference(&fullbox(b"ipma", 0, 1, &body))).unwrap();
        assert_eq!(associations.get(&5), Some(&vec![0usize, 2]));
        assert_eq!(associations.get(&6), Some(&vec![1usize]));
    }

    #[test]
    fn auxc_selects_only_the_alpha_auxiliary_type() {
        let alpha = fullbox(b"auxC", 0, 0, &[AUX_ALPHA, b"\0"].concat());
        assert!(property_of(&reference(&alpha)).alpha);

        let depth = fullbox(b"auxC", 0, 0, b"urn:mpeg:hevc:2015:auxid:1\0");
        assert!(!property_of(&reference(&depth)).alpha);
    }

    #[test]
    fn colr_reads_cicp_and_ignores_an_icc_profile() {
        let set = property_of(&reference(&nclx(1, 2, 6, true)));
        assert_eq!(set.matrix_coefficients, Some(6));
        assert_eq!(set.full_range, Some(true));

        let icc = box_of(b"colr", b"rICC\x00\x00\x00\x00\x00\x01\x00\x02\x00\x06\x80");
        assert_eq!(property_of(&reference(&icc)).matrix_coefficients, None);

        assert!(property_of(&reference(&box_of(b"irot", &[2]))).transformed);
    }

    #[test]
    fn ispe_declares_a_display_size_that_can_be_used() {
        let ispe = fullbox(b"ispe", 0, 0, &words(&[2, 3]));
        assert_eq!(property_of(&reference(&ispe)).ispe, Some((2, 3)));
        // A zero side is a size no layout could use.
        let zero = fullbox(b"ispe", 0, 0, &words(&[2, 0]));
        assert_eq!(property_of(&reference(&zero)).ispe, None);
    }

    #[test]
    fn cicp_coefficients_select_a_matrix() {
        assert_eq!(standard_matrix(1, 2), YuvStandardMatrix::Bt709);
        assert_eq!(standard_matrix(6, 2), YuvStandardMatrix::Bt601);
        assert_eq!(standard_matrix(9, 2), YuvStandardMatrix::Bt2020);
        // An absent coefficient falls back to the height heuristic browsers use.
        assert_eq!(standard_matrix(0, 480), YuvStandardMatrix::Bt601);
        assert_eq!(standard_matrix(0, 1080), YuvStandardMatrix::Bt709);
    }

    #[test]
    fn cropping_keeps_only_the_declared_window() {
        let plane: Vec<u16> = (0..25).collect();
        assert_eq!(crop(&plane, 5, 3, 2).unwrap(), vec![0, 1, 2, 5, 6, 7]);
        // A window reaching past the plane has nothing safe to copy.
        assert!(crop(&plane, 5, 6, 5).is_none());
    }

    #[test]
    fn extents_are_clipped_to_the_bytes_that_exist() {
        let data = b"0123456789";
        let meta = Meta {
            primary: Some(1),
            items: HashMap::new(),
            alpha_edges: Vec::new(),
            premultiplied_edges: Vec::new(),
            idat: Vec::new(),
        };
        let mut item = Item {
            kind: Some(*b"av01"),
            construction: 0,
            extents: vec![(4, 6)],
            properties: PropSet::default(),
        };
        assert_eq!(resolve_extents(data, &meta, &item).unwrap(), b"456789");

        // An extent longer than the container, and one whose end overflows.
        item.extents = vec![(4, 7)];
        assert!(resolve_extents(data, &meta, &item).is_none());
        item.extents = vec![(8, u64::from(u32::MAX))];
        assert!(resolve_extents(data, &meta, &item).is_none());
        // Method 2 points at a URI, which is never fetched.
        item.extents = vec![(0, 4)];
        item.construction = 2;
        assert!(resolve_extents(data, &meta, &item).is_none());
    }

    #[test]
    fn extents_that_repeat_a_range_are_refused_before_the_copy() {
        let data = vec![3u8; 64];
        let meta = Meta {
            primary: Some(1),
            items: HashMap::new(),
            alpha_edges: Vec::new(),
            premultiplied_edges: Vec::new(),
            idat: Vec::new(),
        };
        let item = |construction: u8, extents: Vec<(u64, u64)>| Item {
            kind: Some(*b"av01"),
            construction,
            extents,
            properties: PropSet::default(),
        };

        // Two halves of the container: what a legitimate file's extents add up to.
        assert_eq!(
            resolve_extents(&data, &meta, &item(0, vec![(0, 32), (32, 32)]))
                .unwrap()
                .len(),
            64
        );
        // Each extent is inside the container, so only a total across them can see
        // that the third one repeats the first.
        assert!(resolve_extents(&data, &meta, &item(0, vec![(0, 32), (0, 32), (0, 32)])).is_none());
        // The same through `idat`, whose length is the container for method 1.
        let meta = Meta {
            idat: vec![5u8; 40],
            ..meta
        };
        assert_eq!(
            resolve_extents(&data, &meta, &item(1, vec![(0, 40)]))
                .unwrap()
                .len(),
            40
        );
        assert!(resolve_extents(&data, &meta, &item(1, vec![(0, 40), (0, 1)])).is_none());
    }

    /// A still-image file whose primary item is `color` and whose auxiliary alpha
    /// item is `alpha`. The `mdat` boxes come first, so the item offsets are known
    /// while `meta` is written, which ISOBMFF allows.
    fn still_file(color: &[u8], alpha: &[u8]) -> Vec<u8> {
        let ftyp = box_of(
            b"ftyp",
            &[&b"avif"[..], &[0, 0, 0, 0x20], b"avifmif1"].concat(),
        );
        let color_at = ftyp.len() + 8;
        let color_box = box_of(b"mdat", color);
        let alpha_at = color_at + color_box.len();
        let alpha_box = box_of(b"mdat", alpha);
        let items = 1 + u16::from(!alpha.is_empty());

        let mut iloc = vec![0x44, 0x00];
        iloc.extend_from_slice(&shorts(&[items]));
        iloc.extend_from_slice(&shorts(&[1, 0, 1]));
        iloc.extend_from_slice(&words(&[color_at as u32, color.len() as u32]));
        if items == 2 {
            iloc.extend_from_slice(&shorts(&[2, 0, 1]));
            iloc.extend_from_slice(&words(&[alpha_at as u32, alpha.len() as u32]));
        }

        let mut entries = shorts(&[items]);
        entries.extend_from_slice(&fullbox(
            b"infe",
            2,
            0,
            &[&shorts(&[1, 0])[..], b"av01", b"Color\0"].concat(),
        ));
        if items == 2 {
            entries.extend_from_slice(&fullbox(
                b"infe",
                2,
                0,
                &[&shorts(&[2, 0])[..], b"auxl", b"Alpha\0"].concat(),
            ));
        }

        // `ipco` properties, which `ipma` then attaches by one-based index.
        let ipco = box_of(
            b"ipco",
            &[
                fullbox(b"ispe", 0, 0, &words(&[2, 2])),
                fullbox(b"pixi", 0, 0, &[3, 8, 8, 8]),
                fullbox(b"auxC", 0, 0, &[AUX_ALPHA, b"\0"].concat()),
                nclx(1, 1, 2, false),
            ]
            .concat(),
        );
        let mut ipma = words(&[u32::from(items)]);
        ipma.extend_from_slice(&shorts(&[1]));
        ipma.extend_from_slice(&[3, 1, 2, 4]);
        if items == 2 {
            ipma.extend_from_slice(&shorts(&[2]));
            ipma.extend_from_slice(&[2, 1, 3]);
        }

        let mut meta = vec![0, 0, 0, 0];
        meta.extend_from_slice(&fullbox(b"pitm", 0, 0, &shorts(&[1])));
        meta.extend_from_slice(&fullbox(b"iloc", 0, 0, &iloc));
        meta.extend_from_slice(&fullbox(b"iinf", 0, 0, &entries));
        if items == 2 {
            let auxl = fullbox(b"auxl", 0, 0, &shorts(&[1, 1, 2]));
            meta.extend_from_slice(&fullbox(b"iref", 0, 0, &auxl));
        }
        let iprp = box_of(b"iprp", &[ipco, fullbox(b"ipma", 0, 0, &ipma)].concat());
        meta.extend_from_slice(&iprp);

        let mut out = ftyp;
        out.extend_from_slice(&color_box);
        out.extend_from_slice(&alpha_box);
        out.extend_from_slice(&box_of(b"meta", &meta));
        out
    }

    #[test]
    fn a_still_item_yields_its_payload_and_properties() {
        let avif = parse(&still_file(b"\x0a\x0b\x0c\x0d", b"\xfe\xff")).unwrap();
        assert_eq!((avif.width, avif.height), (2, 2));
        assert_eq!(avif.frames.len(), 1);
        assert_eq!(avif.frames[0].color, vec![0x0a, 0x0b, 0x0c, 0x0d]);
        assert_eq!(avif.frames[0].alpha.as_deref(), Some(&[0xfe, 0xff][..]));
        assert_eq!(avif.bit_depth, Some(8));
        assert_eq!(avif.matrix_coefficients, Some(2));
        assert_eq!(avif.full_range, Some(false));
        assert!(!avif.is_animated());
    }

    #[test]
    fn a_still_file_with_no_alpha_item_has_no_alpha_plane() {
        let avif = parse(&still_file(b"\x0a\x0b", b"")).unwrap();
        assert_eq!(avif.frames[0].alpha, None);
    }

    #[test]
    fn an_iref_edge_finds_the_alpha_item() {
        // The `auxC` property is dropped, leaving only the reference to say that
        // item 2 belongs to item 1.
        let mut file = still_file(b"\x0a\x0b", b"\x0c\x0d");
        let at = box_at(&file, b"auxC") + 12;
        file[at..at + 4].copy_from_slice(b"pixi");
        assert_eq!(
            parse(&file).unwrap().frames[0].alpha.as_deref(),
            Some(&[0x0c, 0x0d][..])
        );
    }

    #[test]
    fn an_auxc_hint_alone_finds_the_alpha_item() {
        // Some encoders write no `iref` box at all.
        let mut file = still_file(b"\x0a\x0b", b"\x0c\x0d");
        let ty = box_at(&file, b"iref") + 4;
        file[ty..ty + 4].copy_from_slice(b"nope");
        assert_eq!(
            parse(&file).unwrap().frames[0].alpha.as_deref(),
            Some(&[0x0c, 0x0d][..])
        );
    }

    /// A `trak` box for `id` whose samples sit at `runs`, 2x2 and 40 ms apiece.
    fn trak(id: u32, runs: &[(usize, usize)], alpha_of: Option<u32>) -> Vec<u8> {
        let mut tkhd = vec![0u8; 8]; // creation and modification time
        tkhd.extend_from_slice(&id.to_be_bytes());
        tkhd.extend_from_slice(&vec![0u8; 60]); // duration through transform
        tkhd.extend_from_slice(&words(&[2 << 16, 2 << 16])); // 16.16 width, height

        let tref = match alpha_of {
            Some(target) => box_of(b"tref", &fullbox(b"auxl", 0, 0, &target.to_be_bytes())),
            None => Vec::new(),
        };

        let mut mdhd = vec![0u8; 8];
        mdhd.extend_from_slice(&1000u32.to_be_bytes()); // timescale
        mdhd.extend_from_slice(&vec![0u8; 8]); // duration, language, quality

        let count = u32::try_from(runs.len()).expect("a test track is short");
        let entry = box_of(
            b"av01",
            &[
                vec![0u8; 76], // the fixed fields of a `VisualSampleEntry`
                fullbox(b"ispe", 0, 0, &words(&[2, 2])),
                fullbox(b"pixi", 0, 0, &[3, 8, 8, 8]),
                nclx(1, 1, 2, true),
            ]
            .concat(),
        );
        let sizes: Vec<u32> = runs.iter().map(|&(_, length)| length as u32).collect();
        let stbl = box_of(
            b"stbl",
            &[
                fullbox(b"stsd", 0, 0, &[words(&[1]), entry].concat()),
                fullbox(b"stts", 0, 0, &words(&[1, count, 40])),
                // One chunk, holding every sample.
                fullbox(b"stsc", 0, 0, &words(&[1, 1, count, 1])),
                fullbox(b"stsz", 0, 0, &[words(&[0, count]), words(&sizes)].concat()),
                fullbox(
                    b"stco",
                    0,
                    0,
                    &words(&[1, runs.first().copied().unwrap_or((0, 0)).0 as u32]),
                ),
            ]
            .concat(),
        );
        let mdia = box_of(
            b"mdia",
            &[
                fullbox(b"mdhd", 0, 0, &mdhd),
                box_of(b"minf", &[fullbox(b"vmhd", 0, 1, &[0u8; 8]), stbl].concat()),
            ]
            .concat(),
        );
        box_of(
            b"trak",
            &[fullbox(b"tkhd", 0, 0, &tkhd), tref, mdia].concat(),
        )
    }

    /// A sequence file whose color samples are `samples` and whose auxiliary
    /// track, when `alpha` is not empty, carries one payload per frame.
    fn sequence_with(samples: &[&[u8]], alpha: &[&[u8]], fragmented: bool) -> Vec<u8> {
        let ftyp = box_of(
            b"ftyp",
            &[&b"avis"[..], &[0, 0, 0, 0x20], b"avifmif1msf1avis"].concat(),
        );
        let mdat_at = ftyp.len() + 8;
        let mut blob = Vec::new();
        let mut runs = Vec::new();
        for sample in samples {
            runs.push((mdat_at + blob.len(), sample.len()));
            blob.extend_from_slice(sample);
        }
        let mut alpha_runs = Vec::new();
        for sample in alpha {
            alpha_runs.push((mdat_at + blob.len(), sample.len()));
            blob.extend_from_slice(sample);
        }

        let mut tracks = vec![trak(1, &runs, None)];
        if !alpha_runs.is_empty() {
            tracks.push(trak(2, &alpha_runs, Some(1)));
        }
        let mut mvex = Vec::new();
        if fragmented {
            mvex = box_of(b"mvex", &fullbox(b"trex", 0, 0, &words(&[1, 1, 0, 0, 0])));
        }
        let moov = box_of(
            b"moov",
            &[fullbox(b"mvhd", 0, 0, &vec![0u8; 96]), mvex]
                .into_iter()
                .chain(tracks)
                .collect::<Vec<_>>()
                .concat(),
        );

        let mut out = ftyp;
        // The media data precedes `moov`, so the absolute sample offsets it
        // records are known while the track boxes are written.
        out.extend_from_slice(&box_of(b"mdat", &blob));
        out.extend_from_slice(&moov);
        out
    }

    fn sequence_file(samples: &[&[u8]], alpha: &[&[u8]]) -> Vec<u8> {
        sequence_with(samples, alpha, false)
    }

    #[test]
    fn a_sequence_reads_its_sample_table() {
        let avif = parse(&sequence_file(&[b"first", b"second"], &[])).unwrap();
        assert!(avif.is_animated());
        assert_eq!((avif.width, avif.height), (2, 2));
        assert_eq!(avif.frames.len(), 2);
        assert_eq!(avif.frames[0].color, b"first");
        assert_eq!(avif.frames[1].color, b"second");
        // `stts` says 40 ticks at a timescale of 1000.
        assert_eq!(avif.frames[0].duration_ms, 40);
        assert_eq!(avif.bit_depth, Some(8));
        assert_eq!(avif.full_range, Some(true));
    }

    #[test]
    fn an_auxiliary_track_becomes_the_alpha_plane() {
        let avif = parse(&sequence_file(&[b"abcd", b"efgh"], &[b"wxyz", b"1234"])).unwrap();
        assert_eq!(avif.frames.len(), 2);
        assert_eq!(avif.frames[0].color, b"abcd");
        assert_eq!(avif.frames[0].alpha.as_deref(), Some(&b"wxyz"[..]));
        assert_eq!(avif.frames[1].alpha.as_deref(), Some(&b"1234"[..]));
    }

    #[test]
    fn a_fragmented_sequence_is_refused() {
        // `mvex` means the samples live in `moof` boxes, which this reader skips.
        let file = sequence_with(&[b"only"], &[], true);
        assert_eq!(parse(&file).err(), Some("fragmented AVIF is not supported"));
    }

    #[test]
    fn a_sequence_without_a_sample_table_is_refused() {
        // An empty `stsz` leaves the track with nothing to read, so no track can
        // serve as the picture.
        let file = sequence_file(&[], &[]);
        assert_eq!(parse(&file).err(), Some("AVIF sequence has no video track"));
    }

    #[test]
    fn a_foreign_brand_and_a_grid_are_refused() {
        assert_eq!(
            parse(b"not an isobmff file at all").err(),
            Some("not an ISOBMFF file")
        );
        let heic = box_of(b"ftyp", b"heic\0\0\0\0heicmif1");
        assert_eq!(parse(&heic).err(), Some("unrecognized AVIF brand"));

        let mut file = still_file(b"\x0a\x0b", b"");
        let at = box_at(&file, b"infe");
        file[at + 16..at + 20].copy_from_slice(b"grid");
        assert_eq!(parse(&file).err(), Some("gridded AVIF is not supported"));
    }

    #[test]
    fn an_absurd_size_is_refused_before_any_pixel_work() {
        let mut file = still_file(b"\x0a\x0b", b"");
        let at = box_at(&file, b"ispe");
        file[at + 12..at + 20].copy_from_slice(&words(&[100_000, 100_000]));
        assert_eq!(parse(&file).err(), Some("AVIF is too large"));
    }

    /// `stts` body for `entries` of (`sample_count`, `sample_delta`).
    fn stts_box(entries: &[(u32, u32)]) -> Vec<u8> {
        let count = u32::try_from(entries.len()).expect("a test list is short");
        let mut body = words(&[count]);
        for (repeat, delta) in entries {
            body.extend_from_slice(&words(&[*repeat, *delta]));
        }
        fullbox(b"stts", 0, 0, &body)
    }

    #[test]
    fn a_track_without_a_timescale_still_cannot_grow_the_duration_list() {
        // F2's file: brand `avif`, one `trak` and no `meta`, so the sequence path
        // reads it, and no `mdhd`, so the timescale stays 0. The `stts` claims
        // 4 294 967 280 samples twice over for a track that has one sample.
        let stbl = box_of(
            b"stbl",
            &[
                fullbox(b"stsz", 0, 0, &words(&[8, 1])),
                fullbox(b"stco", 0, 0, &words(&[1, 24])),
                stts_box(&[(0xFFFF_FFF0, 40), (0xFFFF_FFF0, 40)]),
            ]
            .concat(),
        );
        // A `tkhd` whose last eight bytes are 16.16 width and height is what makes
        // `sequence` accept the track at all, and so read its durations.
        let mut track = vec![0u8; 8];
        track.extend_from_slice(&1u32.to_be_bytes());
        track.extend_from_slice(&vec![0u8; 60]);
        track.extend_from_slice(&words(&[2 << 16, 2 << 16]));
        let tkhd = fullbox(b"tkhd", 0, 0, &track);
        let mdia = box_of(b"mdia", &box_of(b"minf", &stbl));
        let moov = box_of(b"moov", &box_of(b"trak", &[tkhd, mdia].concat()));
        let ftyp = box_of(
            b"ftyp",
            &[&b"avif"[..], &[0, 0, 0, 0x20], b"avifmif1"].concat(),
        );
        let file = [ftyp, moov].concat();
        assert!(file.len() < 250, "the attack file is {} bytes", file.len());
        let avif = parse(&file).expect("the durations are clamped, not fatal");
        assert_eq!(avif.frames.len(), 1);
        assert_eq!(avif.frames[0].duration_ms, 0);

        // The clamp itself: the same `stts` fills one entry per sample the track has,
        // and the timescale only picks the value stored.
        let table = box_of(b"stbl", &stts_box(&[(0xFFFF_FFF0, 40), (0xFFFF_FFF0, 40)]));
        let stbl = reference(&table);
        assert_eq!(sample_durations(&stbl, 0, 0), Vec::<u32>::new());
        assert_eq!(sample_durations(&stbl, 0, 2), vec![0u32, 0u32]);
        assert_eq!(sample_durations(&stbl, 1000, 2), vec![40u32, 40u32]);
        assert_eq!(
            sample_durations(&stbl, 0, 4 * MAX_SAMPLES).len(),
            MAX_SAMPLES
        );
    }

    /// A `trak` whose `stsz` declares `count` samples of `size` bytes and whose
    /// `stco` points every one of them at the start of the file, with no `stsc` so
    /// that each chunk yields one sample. A legal track lays its samples out one
    /// after another, so this table describes media data that cannot exist.
    fn repeated_sample_trak(count: usize, size: u32) -> Vec<u8> {
        let count = u32::try_from(count).expect("a test track is short");
        let mut tkhd = vec![0u8; 8];
        tkhd.extend_from_slice(&1u32.to_be_bytes());
        tkhd.extend_from_slice(&vec![0u8; 60]);
        tkhd.extend_from_slice(&words(&[2 << 16, 2 << 16]));

        let mut mdhd = vec![0u8; 8];
        mdhd.extend_from_slice(&1000u32.to_be_bytes());
        mdhd.extend_from_slice(&vec![0u8; 8]);

        let mut offsets = words(&[count]);
        offsets.extend_from_slice(&vec![0u8; 4 * count as usize]);
        let stbl = box_of(
            b"stbl",
            &[
                fullbox(b"stsz", 0, 0, &words(&[size, count])),
                fullbox(b"stco", 0, 0, &offsets),
                stts_box(&[(count, 40)]),
            ]
            .concat(),
        );
        let mdia = box_of(
            b"mdia",
            &[fullbox(b"mdhd", 0, 0, &mdhd), box_of(b"minf", &stbl)].concat(),
        );
        box_of(b"trak", &[fullbox(b"tkhd", 0, 0, &tkhd), mdia].concat())
    }

    /// A brand-`avif` file with no `meta` and one track of `count` overlapping
    /// samples, each of `size` bytes.
    fn repeated_sample_file(count: usize, size: u32) -> Vec<u8> {
        let ftyp = box_of(
            b"ftyp",
            &[&b"avif"[..], &[0, 0, 0, 0x20], b"avifmif1"].concat(),
        );
        let moov = box_of(
            b"moov",
            &[
                fullbox(b"mvhd", 0, 0, &vec![0u8; 96]),
                repeated_sample_trak(count, size),
            ]
            .concat(),
        );
        let mut out = ftyp;
        out.extend_from_slice(&box_of(b"mdat", &vec![0x20u8; size as usize]));
        out.extend_from_slice(&moov);
        out
    }

    #[test]
    fn samples_that_repeat_a_range_are_refused_before_the_copy() {
        // F3a: 8192 samples of four KiB, all at offset 0. Every one of them is
        // inside the container, so before the running total the only gate was the
        // count, and the copies came to 4096 times the file.
        let file = repeated_sample_file(MAX_SAMPLES, 4096);
        assert!(
            file.len() < 64 * 1024,
            "the attack file is {} bytes",
            file.len()
        );
        assert_eq!(
            parse(&file).err(),
            Some("AVIF sequence sample is out of bounds")
        );

        // The same rule in `materialize`, where the two runs of a file's first half
        // fill the budget and a third has nowhere to come from.
        let data = vec![7u8; 8192];
        let track = |samples: Vec<(u64, u64)>| Track {
            id: 1,
            alpha_of: None,
            width: 2,
            height: 2,
            properties: PropSet::default(),
            samples,
            durations: Vec::new(),
        };
        assert_eq!(
            materialize(&data, &track(vec![(0, 4096), (4096, 4096)]))
                .unwrap()
                .iter()
                .map(|sample| sample.len())
                .sum::<usize>(),
            8192
        );
        assert!(materialize(&data, &track(vec![(0, 4096), (0, 4096), (0, 4096)])).is_none());
    }

    /// A still file whose primary `av01` item is 2x2 and whose `iloc` names
    /// `extents` through `method`, with 4 KiB of media data in an `mdat` for
    /// method 0 and in an `idat` for method 1.
    fn extent_file(method: u8, extents: &[(u32, u32)]) -> Vec<u8> {
        let ftyp = box_of(
            b"ftyp",
            &[&b"avif"[..], &[0, 0, 0, 0x20], b"avifmif1"].concat(),
        );
        let media = vec![0x10u8; 4096];
        let mdat = box_of(b"mdat", &media);
        let idat = box_of(b"idat", &media);

        let mut iloc = vec![0x44, 0x00];
        iloc.extend_from_slice(&shorts(&[1, 1, u16::from(method)]));
        iloc.extend_from_slice(&shorts(&[u16::try_from(extents.len()).unwrap()]));
        for (offset, length) in extents {
            iloc.extend_from_slice(&words(&[*offset, *length]));
        }
        let iloc = fullbox(b"iloc", u8::from(method != 0), 0, &iloc);

        let infe = fullbox(
            b"infe",
            2,
            0,
            &[&shorts(&[1, 0])[..], b"av01", b"Color\0"].concat(),
        );
        let ipco = box_of(
            b"ipco",
            &[
                fullbox(b"ispe", 0, 0, &words(&[2, 2])),
                fullbox(b"pixi", 0, 0, &[3, 8, 8, 8]),
            ]
            .concat(),
        );
        let ipma = [words(&[1]), shorts(&[1]), vec![1, 1]].concat();
        let iprp = box_of(b"iprp", &[ipco, fullbox(b"ipma", 0, 0, &ipma)].concat());

        let mut body = vec![0, 0, 0, 0];
        body.extend_from_slice(&fullbox(b"pitm", 0, 0, &shorts(&[1])));
        body.extend_from_slice(&iloc);
        body.extend_from_slice(&fullbox(
            b"iinf",
            0,
            0,
            &[&shorts(&[1])[..], &infe].concat(),
        ));
        if method != 0 {
            body.extend_from_slice(&idat);
        }
        body.extend_from_slice(&iprp);

        let mut out = ftyp;
        out.extend_from_slice(&mdat);
        out.extend_from_slice(&box_of(b"meta", &body));
        out
    }

    #[test]
    fn extents_that_multiply_the_container_are_refused_in_both_methods() {
        // F3b: 4096 extents naming the whole 4 KiB of media data, through the file
        // (method 0) and through `idat` (method 1).
        let repeated = vec![(0u32, 4096u32); MAX_EXTENTS as usize];
        for method in [0, 1] {
            let file = extent_file(method, &repeated);
            assert!(
                file.len() < 64 * 1024,
                "method {method} attack file is {} bytes",
                file.len()
            );
            assert_eq!(
                parse(&file).err(),
                Some("AVIF primary item is out of bounds"),
                "method {method}"
            );
        }

        // The same files with extents that add up to the container are read.
        let avif = parse(&extent_file(0, &[(0, 2048), (2048, 2048)])).unwrap();
        assert_eq!(avif.frames[0].color.len(), 4096);
        let avif = parse(&extent_file(1, &[(0, 2048), (2048, 2048)])).unwrap();
        assert_eq!(avif.frames[0].color.len(), 4096);
    }

    #[test]
    fn the_container_budgets_still_let_a_real_file_through() {
        // The tree's own fixtures. Their full decode is checked by
        // `a_still_image_decodes_to_its_declared_size` and
        // `a_sequence_decodes_every_sample_it_declares`; here the point is that the
        // budgets added for the hostile files do not refuse these.
        for data in [STILL, ALPHA, DEEP] {
            let avif = parse(data).expect("a real still AVIF must still parse");
            assert_eq!(avif.frames.len(), 1);
            assert!(avif.frames[0].color.len() <= data.len());
        }
        let avif = parse(SEQUENCE).expect("a real AVIF sequence must still parse");
        assert!(avif.frames.len() > 1);
        let copied: usize = avif
            .frames
            .iter()
            .map(|frame| frame.color.len() + frame.alpha.as_ref().map_or(0, |alpha| alpha.len()))
            .sum();
        assert!(
            copied <= 2 * SEQUENCE.len(),
            "one color track and one alpha track, each stored once in the file"
        );

        // The smallest legitimate forms built here: a 2x2 still with an alpha item,
        // and a two-frame sequence.
        let still = parse(&still_file(b"\x0a\x0b\x0c\x0d", b"\xfe\xff")).unwrap();
        assert_eq!((still.width, still.height), (2, 2));
        assert_eq!(still.frames[0].color, vec![0x0a, 0x0b, 0x0c, 0x0d]);
        assert_eq!(still.frames[0].alpha.as_deref(), Some(&[0xfe, 0xff][..]));
        let two = parse(&sequence_file(&[b"first", b"second"], &[])).unwrap();
        assert_eq!(two.frames.len(), 2);
        assert_eq!(two.frames[0].color, b"first");
        assert_eq!(two.frames[1].color, b"second");
        assert_eq!(two.frames[0].duration_ms, 40);
    }

    /// Everything this module accepts must also survive an attempt to decode it.
    fn probe(data: &[u8]) {
        if let Ok(avif) = parse(data) {
            assert!(avif.width > 0 && avif.height > 0);
            assert!(!avif.frames.is_empty());
            let pixels = u64::from(avif.width) * u64::from(avif.height);
            assert!(pixels * 4 <= MAX_OUTPUT);
            assert!(pixels * 4 * avif.frames.len() as u64 <= MAX_SEQUENCE_OUTPUT);
        }
        // A broken file has to come back as `None`. Reaching the next line at all
        // is what this check is about.
        let _ = load_from_memory(data, CorsStatus::Safe);
    }

    #[test]
    fn a_truncated_file_fails_without_panicking() {
        for data in [STILL, DEEP, ALPHA] {
            for cut in 0..=data.len() {
                probe(&data[..cut]);
            }
        }
        // The sequence is big enough that a byte-for-byte sweep costs more than it
        // teaches.
        for cut in (0..=SEQUENCE.len()).step_by(541) {
            probe(&SEQUENCE[..cut]);
        }
    }

    /// The byte ranges of the top-level `mdat` payloads, which hold the AV1
    /// bitstreams rather than anything this module parses.
    fn media_ranges(data: &[u8]) -> Vec<(usize, usize)> {
        let base = data.as_ptr() as usize;
        Boxes::new(data)
            .filter(|box_| &box_.ty == b"mdat")
            .map(|box_| {
                let start = box_.payload.as_ptr() as usize - base;
                (start, start + box_.payload.len())
            })
            .collect()
    }

    #[test]
    fn a_mutated_container_byte_fails_without_panicking() {
        for data in [STILL, ALPHA, DEEP] {
            // Handing rav1d a corrupted bitstream is out of scope here: rav1d
            // 1.1.0 unwraps an absent frame header in its own error path
            // (src/decode.rs, `on_error`), and because that runs inside an
            // `extern "C"` function the process aborts instead of returning an
            // error. Only the container, which this module reads, is swept.
            let media = media_ranges(data);
            for index in 0..data.len() {
                if media
                    .iter()
                    .any(|&(start, end)| start <= index && index < end)
                {
                    continue;
                }
                let mut mutated = data.to_vec();
                mutated[index] ^= 0xff;
                probe(&mutated);
            }
        }
        let media = media_ranges(SEQUENCE);
        for index in (0..SEQUENCE.len()).step_by(997) {
            if media
                .iter()
                .any(|&(start, end)| start <= index && index < end)
            {
                continue;
            }
            let mut mutated = SEQUENCE.to_vec();
            mutated[index] ^= 0xff;
            probe(&mutated);
        }
    }

    #[test]
    fn a_still_image_decodes_to_its_declared_size() {
        let image = load_from_memory(STILL, CorsStatus::Safe).expect("green.avif must decode");
        assert_eq!((image.metadata.width, image.metadata.height), (2, 2));
        assert_eq!(image.frames.len(), 1);
        assert!(image.loop_count.is_none());
        assert!(image.is_opaque, "with no alpha plane every pixel is opaque");

        let pixels = &image.bytes[image.frames[0].byte_range.clone()];
        assert_eq!(pixels.len(), 2 * 2 * 4);
        for pixel in pixels.chunks_exact(4) {
            assert_eq!(pixel[3], 255);
            assert!(
                pixel[1] > pixel[0] && pixel[1] > pixel[2],
                "the file is green, and it came out green: {pixels:?}"
            );
        }
    }

    /// A `pixi` property box, one of the config boxes a sample entry carries.
    fn pixi_box() -> Vec<u8> {
        fullbox(b"pixi", 0, 0, &[3, 8, 8, 8])
    }

    #[test]
    fn an_alpha_plane_is_carried_through() {
        let image = load_from_memory(ALPHA, CorsStatus::Safe)
            .expect("pattern-srgb-transparent.avif must decode");
        assert_eq!((image.metadata.width, image.metadata.height), (20, 20));
        assert!(!image.is_opaque);

        let pixels = &image.bytes[image.frames[0].byte_range.clone()];
        assert!(
            pixels
                .chunks_exact(4)
                .all(|pixel| pixel[3] > 0 && pixel[3] < 255),
            "the fixture is meant to be translucent, not clear"
        );
        // The file has no `prem` edge, so its color and alpha are independent and
        // the stored pixels have to be multiplied by the time they get here. A
        // second multiplication on already associated color would also pass this,
        // which is why the alpha itself is checked above.
        for pixel in pixels.chunks_exact(4) {
            assert!(
                pixel[..3].iter().all(|channel| *channel <= pixel[3]),
                "color {pixel:?} is brighter than its alpha of {}",
                pixel[3]
            );
        }
        assert!(
            pixels.chunks_exact(4).any(|pixel| pixel[0] > 0),
            "the color did not survive the multiplication"
        );
    }

    #[test]
    fn an_unsignalled_alpha_is_still_multiplied_in() {
        // Without a `prem` edge AVIF keeps color and alpha independent, so the
        // shared premultiplication step in `decoding` still has to run.
        let decoder = DefaultImageDecoder::make_decoder(ImageFormat::Avif, ALPHA).unwrap();
        assert!(!decoder.alpha_is_associated());
    }

    #[test]
    fn a_prem_edge_names_the_alpha_it_multiplies() {
        // `auxl` points from the alpha image to the color one, `prem` the other
        // way round, so the two directions cannot be read with one call.
        let iref = fullbox(
            b"iref",
            0,
            0,
            &[
                fullbox(b"auxl", 0, 0, &shorts(&[2, 1, 1])),
                fullbox(b"prem", 0, 0, &shorts(&[1, 1, 2])),
            ]
            .concat(),
        );
        assert_eq!(parse_iref(&reference(&iref), b"auxl"), vec![(2, 1)]);
        assert_eq!(parse_iref(&reference(&iref), b"prem"), vec![(1, 2)]);

        let meta = fullbox(b"meta", 0, 0, &iref);
        let parsed = read_meta(&reference(&meta)).unwrap();
        assert_eq!(parsed.alpha_edges, vec![(2, 1)]);
        assert_eq!(parsed.premultiplied_edges, vec![(1, 2)]);
    }

    #[test]
    fn a_sample_entry_starts_where_its_config_boxes_do() {
        // ISO/IEC 14496-12 gives a visual sample entry 76 bytes of fixed fields;
        // ffmpeg spends two more before `av1C`.
        let entry = [&vec![0u8; 76][..], &pixi_box()].concat();
        assert_eq!(
            sample_entry_children(&entry).map(<[u8]>::len),
            Some(pixi_box().len())
        );

        let entry = [&vec![0u8; 76][..], &[0xff, 0xff], &pixi_box()].concat();
        assert_eq!(
            sample_entry_children(&entry).map(<[u8]>::len),
            Some(pixi_box().len())
        );

        // A payload that holds nothing recognizable stays unread.
        assert_eq!(sample_entry_children(&vec![0u8; 200]), None);
    }

    #[test]
    fn a_sequence_decodes_every_sample_it_declares() {
        let image =
            load_from_memory(SEQUENCE, CorsStatus::Safe).expect("animated-avif.avif must decode");
        assert_eq!((image.metadata.width, image.metadata.height), (2, 2));
        assert!(image.frames.len() > 1, "a sequence has several frames");
        assert!(matches!(image.loop_count, Some(Repeat::Infinite)));
        let first = image.bytes[image.frames[0].byte_range.clone()].to_vec();
        for frame in &image.frames {
            assert_eq!(frame.byte_range.len(), 2 * 2 * 4);
            assert!(frame.delay.is_some(), "every sample states its duration");
        }
        // At least one sample differs from the first, which only holds if each one
        // was decoded rather than the first being repeated.
        assert!(
            image.frames[1..]
                .iter()
                .any(|frame| image.bytes[frame.byte_range.clone()] != first),
            "every decoded frame came out identical: {first:?}"
        );
    }

    #[test]
    fn twelve_bit_422_color_decodes() {
        let image = load_from_memory(DEEP, CorsStatus::Safe)
            .expect("four-colors-full-range-hlg-422-12bpc.avif must decode");
        assert_eq!((image.metadata.width, image.metadata.height), (320, 240));
        assert!(image.is_opaque);

        let pixels = &image.bytes[image.frames[0].byte_range.clone()];
        let at = |x: u32, y: u32| {
            let start = usize::try_from((y * 320 + x) * 4).unwrap();
            [pixels[start], pixels[start + 1], pixels[start + 2]]
        };
        // The file is four colors, so the quadrants cannot come out the same even
        // after 4:2:2 chroma sharing.
        assert_ne!(at(4, 4), at(315, 4));
        assert_ne!(at(4, 4), at(4, 235));
    }
}
