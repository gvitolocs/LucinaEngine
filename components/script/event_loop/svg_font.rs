/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::{Arc, Mutex};

use app_units::Au;
use fonts::{
    FallbackFontSelectionOptions, FontContext, FontData, FontDescriptor, FontFamilyDescriptor,
    FontSearchScope, fallback_font_families,
};
use icu_locale_core::subtags::Language;
use net_traits::image_cache::FontResolver;
use resvg::usvg::{Font, FontFamily, FontStretch, FontStyle, fontdb};
use rustc_hash::FxHashMap;
use style::computed_values::font_optical_sizing::T as FontOpticalSizing;
use style::properties::longhands::font_variant_caps::computed_value::T as FontVariantCaps;
use style::values::computed::font::{
    FamilyName, FontFamilyNameSyntax, GenericFontFamily, SingleFontFamily,
};
use style::values::computed::{
    FontStyle as ServoFontStyle, FontSynthesis, FontWeight, FontWidth as ServoFontWidth,
};
use webrender_api::FontVariation;

/// A font face which has been read from the system font service.
///
/// A `fontdb::ID` identifies a face only within the [`fontdb::Database`] which allocated it, and
/// each SVG decode rasterizes against a database of its own, so an ID cannot be cached across
/// decodes. The binary the face was parsed from can be, and [`FontCache::localize`] turns it back
/// into an ID of whichever database is being resolved against.
#[derive(Clone, MallocSizeOf)]
struct CachedFace {
    /// The font binary which this face was parsed from. Shared between databases, so resolving a
    /// cached face in another database never copies the binary.
    #[conditional_malloc_size_of]
    data: Arc<FontData>,
    /// The index of this face within [`Self::data`], which is nonzero for a font collection.
    index: u32,
}

impl CachedFace {
    fn new(data: FontData, index: u32) -> Self {
        Self {
            data: Arc::new(data),
            index,
        }
    }

    fn source(&self) -> fontdb::Source {
        fontdb::Source::Binary(self.data.clone())
    }

    /// Another face of the same binary, which is what every face of a font collection is.
    fn with_index(&self, index: u32) -> Self {
        Self {
            data: self.data.clone(),
            index,
        }
    }

    fn bytes(&self) -> &[u8] {
        let data: &FontData = &self.data;
        data.as_ref()
    }

    /// Checks whether a face of some database is this face, by comparing the binary it was
    /// parsed from. [`Self::data`] stays alive as long as the cache holds it, so the same address
    /// and length can only be this same font file.
    fn is_face_of(&self, face: &fontdb::FaceInfo) -> bool {
        let fontdb::Source::Binary(source) = &face.source else {
            return false;
        };
        let bytes = self.bytes();
        let source: &[u8] = source.as_ref().as_ref();
        face.index == self.index && source.len() == bytes.len() && source.as_ptr() == bytes.as_ptr()
    }
}

/// Every face this resolver has read, and the database whose IDs describe them.
///
/// The IDs in the caches below are only valid inside [`Self::canonical`], which is why each
/// lookup ends in [`Self::localize`]: an SVG decode which is handed the ID of another decode's
/// database cannot use it. `usvg` looks the ID up in its own database, finds no face there and
/// quietly drops every glyph of every `<text>` element which needed that font.
#[derive(Default, MallocSizeOf)]
struct FontCache {
    /// Contains exactly the faces of [`Self::faces`], in the order they were read.
    #[conditional_malloc_size_of]
    canonical: Arc<fontdb::Database>,
    /// A canonical ID mapped to the face it describes.
    faces: FxHashMap<fontdb::ID, CachedFace>,
    /// Cache for `Font` to canonical ID.
    font_ids: FxHashMap<Font, fontdb::ID>,
    /// Cache for a character to the canonical IDs of the faces which can render it, in the order
    /// in which they should be tried.
    fallback_ids: FxHashMap<char, Vec<fontdb::ID>>,
}

impl FontCache {
    /// Adds a face to [`Self::canonical`] and returns the ID it got there.
    fn record(&mut self, face: CachedFace) -> Option<fontdb::ID> {
        if let Some(id) = Self::find_in(&self.canonical, &face) {
            return Some(id);
        }

        let canonical = Arc::make_mut(&mut self.canonical);
        let ids = canonical.load_font_source(face.source());
        // Loading a collection parses one face per index, all of them sharing this binary, and a
        // face which fails to parse is absent from the IDs it returns. Their indices are read
        // back from the database, so that every face of the binary is recorded even when one of
        // them was skipped.
        for loaded in ids {
            if let Some(info) = canonical.face(loaded) {
                self.faces.insert(loaded, face.with_index(info.index));
            }
        }
        Self::find_in(canonical, &face)
    }

    /// Caches the face of `font` under the ID which [`Self::record`] gave it.
    fn remember_font(&mut self, font: &Font, face: CachedFace) {
        if let Some(id) = self.record(face) {
            self.font_ids.insert(font.clone(), id);
        }
    }

    /// Caches the faces which can render `character`, under the canonical IDs of those which
    /// could be read. A character with no font at all is left uncached, so that it is looked for
    /// again once a web font has loaded.
    fn remember_fallback_faces(&mut self, character: char, faces: Vec<CachedFace>) {
        let ids = faces
            .into_iter()
            .filter_map(|face| self.record(face))
            .collect::<Vec<_>>();
        if !ids.is_empty() {
            self.fallback_ids.insert(character, ids);
        }
    }

    fn face_of_font(&self, font: &Font) -> Option<CachedFace> {
        self.font_ids
            .get(font)
            .and_then(|id| self.faces.get(id))
            .cloned()
    }

    fn faces_of_character(&self, character: char) -> Vec<CachedFace> {
        self.fallback_ids
            .get(&character)
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| self.faces.get(id).cloned())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn has_character(&self, character: char) -> bool {
        self.fallback_ids.contains_key(&character)
    }

    /// Returns the ID which `face` has in `database`, reading it into `database` when `database`
    /// does not contain it yet.
    ///
    /// The ID this returns always resolves in `database`, which is the guarantee
    /// [`FontResolver`] makes and the one an SVG decode needs to be able to shape its text.
    fn localize(
        &self,
        database: &mut Arc<fontdb::Database>,
        face: &CachedFace,
    ) -> Option<fontdb::ID> {
        if let Some(id) = Self::find_in(&**database, face) {
            return Some(id);
        }
        let loaded = Arc::make_mut(database);
        loaded.load_font_source(face.source());
        Self::find_in(loaded, face)
    }

    /// [`Self::localize`], for the faces of a character which the caller has already tried.
    ///
    /// A face which is not in `database` yet cannot have an ID in `excluded`, which only holds
    /// IDs of `database`, so reading such a face in can never produce an excluded ID.
    fn localize_unless_excluded(
        &self,
        database: &mut Arc<fontdb::Database>,
        face: &CachedFace,
        excluded: &[fontdb::ID],
    ) -> Option<fontdb::ID> {
        let id = self.localize(database, face)?;
        (!excluded.contains(&id)).then_some(id)
    }

    /// The ID `face` has in `database`, if `database` contains it at all.
    fn find_in(database: &fontdb::Database, face: &CachedFace) -> Option<fontdb::ID> {
        database
            .faces()
            .find(|info| face.is_face_of(info))
            .map(|info| info.id)
    }
}

/// Used to dynamically query fonts used in SVGs and insert them into the fontDB used when rasterizing.
#[derive(MallocSizeOf)]
pub struct SvgFontResolver {
    /// The faces read for the fonts and the characters of every SVG decoded so far.
    cache: Mutex<FontCache>,
    #[conditional_malloc_size_of]
    context: Arc<FontContext>,
}

impl SvgFontResolver {
    pub(crate) fn new(context: Arc<FontContext>) -> Self {
        Self {
            cache: Mutex::new(FontCache::default()),
            context,
        }
    }

    /// The face of `font`, read from the font service and recorded in the cache the first time.
    fn face_for(&self, font: &Font) -> Option<CachedFace> {
        {
            let cache = self.cache.lock().unwrap();
            if let Some(face) = cache.face_of_font(font) {
                return Some(face);
            }
        }
        // Reading a font file can block, so no lock is held while it happens. Two decodes which
        // ask for the same font at the same time both read it, and recording it adds it once.
        let face = self.read_face(font)?;
        let mut cache = self.cache.lock().unwrap();
        cache.remember_font(font, face.clone());
        Some(face)
    }

    /// The faces which can render `character`, in fallback order.
    fn fallback_faces(&self, character: char) -> Vec<CachedFace> {
        let cache = self.cache.lock().unwrap();
        if cache.has_character(character) {
            return cache.faces_of_character(character);
        }
        drop(cache);
        // Reading font files can block, so no lock is held while it happens.
        let faces = self.read_fallback_faces(character);
        let mut cache = self.cache.lock().unwrap();
        cache.remember_fallback_faces(character, faces);
        cache.faces_of_character(character)
    }

    /// Reads the binary of the font which the font service matches for `font`.
    fn read_face(&self, font: &Font) -> Option<CachedFace> {
        let font_descriptor = font_to_fontdescriptor(font);

        for family in font.families() {
            let family_descriptor = FontFamilyDescriptor::new(
                fontfamily_to_singlefontfamily(family),
                FontSearchScope::Any,
            );

            let Some(font_template) = self
                .context
                .matching_templates(&font_descriptor, &family_descriptor)
                .into_iter()
                .next()
            else {
                log::debug!(
                    "Cannot find matching font_template from font {font:?}, font-descriptor {font_descriptor:?}, family_descriptor: {family_descriptor:?} for this family {family:?}"
                );
                continue;
            };

            let Some(font_ref) = self.context.font(font_template, &font_descriptor) else {
                continue;
            };

            let Ok(data_and_index) = font_ref.font_data_and_index() else {
                continue;
            };
            return Some(CachedFace::new(
                data_and_index.data.clone(),
                data_and_index.index,
            ));
        }

        None
    }

    /// Reads every font which the font service offers for `character`, in fallback order.
    fn read_fallback_faces(&self, character: char) -> Vec<CachedFace> {
        let fallback_options =
            FallbackFontSelectionOptions::new(character, None, Language::UNKNOWN);
        let fallback_descriptor = fallback_descriptor();
        let mut faces = Vec::new();

        for family in fallback_font_families(fallback_options) {
            let family_descriptor = FontFamilyDescriptor::new(
                SingleFontFamily::FamilyName(FamilyName {
                    name: family.into(),
                    syntax: FontFamilyNameSyntax::Quoted,
                }),
                FontSearchScope::Any,
            );

            let font_templates = self
                .context
                .matching_templates(&fallback_descriptor, &family_descriptor);

            for font_template in font_templates {
                let Some(font_ref) = self.context.font(font_template, &fallback_descriptor) else {
                    continue;
                };
                if !font_ref.has_glyph_for(character) {
                    continue;
                }

                let Ok(data_and_index) = font_ref.font_data_and_index() else {
                    continue;
                };
                faces.push(CachedFace::new(
                    data_and_index.data.clone(),
                    data_and_index.index,
                ));
            }
        }
        faces
    }
}

fn font_to_fontdescriptor(font: &Font) -> FontDescriptor {
    let style = match font.style() {
        FontStyle::Normal => ServoFontStyle::normal(),
        FontStyle::Italic => ServoFontStyle::ITALIC,
        FontStyle::Oblique => ServoFontStyle::OBLIQUE,
    };

    let width = match font.stretch() {
        FontStretch::UltraCondensed => ServoFontWidth::ULTRA_CONDENSED,
        FontStretch::ExtraCondensed => ServoFontWidth::EXTRA_CONDENSED,
        FontStretch::Condensed => ServoFontWidth::CONDENSED,
        FontStretch::SemiCondensed => ServoFontWidth::SEMI_CONDENSED,
        FontStretch::Normal => ServoFontWidth::NORMAL,
        FontStretch::SemiExpanded => ServoFontWidth::SEMI_EXPANDED,
        FontStretch::Expanded => ServoFontWidth::EXPANDED,
        FontStretch::ExtraExpanded => ServoFontWidth::EXTRA_EXPANDED,
        FontStretch::UltraExpanded => ServoFontWidth::ULTRA_EXPANDED,
    };

    let variation_settings = font
        .variations()
        .iter()
        .map(|variation| FontVariation {
            tag: u32::from_be_bytes(variation.tag),
            value: variation.value,
        })
        .collect();

    FontDescriptor {
        weight: FontWeight::from_float(font.weight() as f32),
        width,
        style,
        variant: FontVariantCaps::Normal,
        pt_size: Au::from_px(16),
        variation_settings,
        synthesis_weight: FontSynthesis::Auto,
        optical_sizing: FontOpticalSizing::Auto,
    }
}

fn fallback_descriptor() -> FontDescriptor {
    FontDescriptor {
        weight: FontWeight::normal(),
        width: ServoFontWidth::hundred(),
        style: ServoFontStyle::normal(),
        variant: FontVariantCaps::Normal,
        pt_size: Au::from_px(16),
        variation_settings: vec![],
        synthesis_weight: FontSynthesis::Auto,
        optical_sizing: FontOpticalSizing::Auto,
    }
}

fn fontfamily_to_singlefontfamily(family: &FontFamily) -> SingleFontFamily {
    match family {
        FontFamily::Serif => SingleFontFamily::Generic(GenericFontFamily::Serif),
        FontFamily::SansSerif => SingleFontFamily::Generic(GenericFontFamily::SansSerif),
        FontFamily::Cursive => SingleFontFamily::Generic(GenericFontFamily::Cursive),
        FontFamily::Fantasy => SingleFontFamily::Generic(GenericFontFamily::Fantasy),
        FontFamily::Monospace => SingleFontFamily::Generic(GenericFontFamily::Monospace),
        FontFamily::Named(name) => SingleFontFamily::FamilyName(FamilyName {
            name: name.as_str().into(),
            syntax: FontFamilyNameSyntax::Quoted,
        }),
    }
}

impl FontResolver for SvgFontResolver {
    fn resolve(&self, font: &Font, database: &mut Arc<fontdb::Database>) -> Option<fontdb::ID> {
        let face = self.face_for(font)?;
        self.cache.lock().unwrap().localize(database, &face)
    }

    fn resolve_fallback(
        &self,
        character: char,
        excluded: &[fontdb::ID],
        database: &mut Arc<fontdb::Database>,
    ) -> Option<fontdb::ID> {
        let faces = self.fallback_faces(character);
        let cache = self.cache.lock().unwrap();
        faces
            .iter()
            .find_map(|face| cache.localize_unless_excluded(database, face, excluded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds the smallest font that `fontdb` parses a face out of: an sfnt header, a record for
    /// the `name` table and a naming table which only carries a family name and a PostScript name,
    /// both spelling `family`.
    ///
    /// `name` is the only table it holds, and the only one a face must have: a naming table which
    /// yields no family name (fontdb-0.24.0/src/lib.rs:1083-1085) or no PostScript name
    /// (:1087-1093) makes `parse_face_info` fail (:1038), so `load_font_source` hands out no ID
    /// for the binary (:205-231). `OS/2` and `post` only carry the style, weight, stretch and
    /// monospaced flag, and fall back to normal, 400 and proportional when they are missing
    /// (:1149-1155, :1174-1177).
    ///
    /// A `fontdb::Database` hands out an ID as it parses a face, so only a binary that really
    /// parses can show what the ID of one database means inside another one.
    fn synthetic_font(family: &str) -> Vec<u8> {
        /// A naming table record for a Windows, Unicode BMP, English (United States) name. The
        /// fields are written in the order `fontdb` reads them, which puts the name ID after the
        /// language and not before it (fontdb-0.24.0/src/ttf_parser/name.rs:76-81). Only a Windows
        /// name with the Unicode BMP encoding is collected as a family name
        /// (fontdb-0.24.0/src/lib.rs:1101, name.rs:44-57).
        fn name_record(name_id: u16, length: u16) -> Vec<u8> {
            let mut record = Vec::with_capacity(12);
            record.extend_from_slice(&3u16.to_be_bytes()); // platformID: Windows.
            record.extend_from_slice(&1u16.to_be_bytes()); // encodingID: Unicode BMP.
            record.extend_from_slice(&0x0409u16.to_be_bytes()); // languageID: en-US.
            record.extend_from_slice(&name_id.to_be_bytes());
            record.extend_from_slice(&length.to_be_bytes());
            record.extend_from_slice(&0u16.to_be_bytes()); // Offset in the string storage.
            record
        }

        let storage: Vec<u8> = family.encode_utf16().flat_map(u16::to_be_bytes).collect();
        let length = storage.len() as u16;
        let records = 2u16; // The family name and the PostScript name.
        let string_offset = 6 + records * 12;

        let mut name_table = Vec::new();
        name_table.extend_from_slice(&0u16.to_be_bytes()); // Format 0.
        name_table.extend_from_slice(&records.to_be_bytes());
        name_table.extend_from_slice(&string_offset.to_be_bytes());
        name_table.extend_from_slice(&name_record(1, length));
        name_table.extend_from_slice(&name_record(6, length));
        name_table.extend_from_slice(&storage);

        let table_offset: u32 = 12 + 16;
        let mut font = Vec::new();
        font.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // TrueType sfnt version.
        font.extend_from_slice(&1u16.to_be_bytes()); // One table.
        font.extend_from_slice(&[0; 6]); // searchRange, entrySelector and rangeShift.
        font.extend_from_slice(b"name");
        font.extend_from_slice(&0u32.to_be_bytes()); // Checksum, which `fontdb` ignores.
        font.extend_from_slice(&table_offset.to_be_bytes());
        font.extend_from_slice(&(name_table.len() as u32).to_be_bytes());
        font.extend_from_slice(&name_table);
        font
    }

    fn cached_face(family: &str) -> CachedFace {
        CachedFace::new(FontData::from_vec(synthetic_font(family)), 0)
    }

    /// A database of one SVG decode: `usvg::Options` starts from an empty one and every decode
    /// task rasterizes against a clone of it.
    fn decode_database() -> Arc<fontdb::Database> {
        Arc::new(fontdb::Database::new())
    }

    fn family_of(database: &fontdb::Database, id: fontdb::ID) -> String {
        database
            .face(id)
            .expect("an ID of a database must resolve in that database")
            .families
            .first()
            .expect("a parsed face has a family name")
            .0
            .clone()
    }

    #[test]
    fn a_cached_face_resolves_in_every_database() {
        let mut cache = FontCache::default();
        let cached = cached_face("Resolver Cached");
        let canonical = cache
            .record(cached.clone())
            .expect("the synthetic font should parse");

        let mut first = decode_database();
        let mut second = decode_database();
        let first_id = cache
            .localize(&mut first, &cached)
            .expect("a cached face must resolve in a fresh database");
        let second_id = cache
            .localize(&mut second, &cached)
            .expect("a cached face must resolve in every fresh database");

        assert_eq!(
            first_id, second_id,
            "one face gets one ID in two databases which started empty"
        );
        assert_eq!(family_of(&first, first_id), "Resolver Cached");
        assert_eq!(family_of(&second, second_id), "Resolver Cached");
        assert_eq!(family_of(&cache.canonical, canonical), "Resolver Cached");
    }

    #[test]
    fn a_cached_face_resolves_around_the_faces_a_database_already_has() {
        let mut cache = FontCache::default();
        let wanted = cached_face("Resolver Wanted");
        let unrelated = cached_face("Resolver Unrelated");
        let canonical = cache.record(wanted.clone()).unwrap();

        let mut database = decode_database();
        let unrelated_id = cache.localize(&mut database, &unrelated).unwrap();
        // The unrelated face took the ID which `canonical` describes inside this database, so
        // returning it here would render `<text>` with the wrong font instead of dropping it.
        let id = cache
            .localize(&mut database, &wanted)
            .expect("a cached face must resolve in a database that has other faces too");

        assert_eq!(family_of(&database, unrelated_id), "Resolver Unrelated");
        assert_eq!(family_of(&database, id), "Resolver Wanted");
        assert_eq!(
            database.len(),
            2,
            "a face must not be read into a database twice"
        );
        assert_eq!(family_of(&cache.canonical, canonical), "Resolver Wanted");
    }

    #[test]
    fn localizing_a_face_twice_does_not_read_it_into_a_database_twice() {
        let cache = FontCache::default();
        let face = cached_face("Resolver Once");
        let mut database = decode_database();

        let first = cache.localize(&mut database, &face).unwrap();
        let second = cache.localize(&mut database, &face).unwrap();

        assert_eq!(first, second);
        assert_eq!(database.len(), 1);
    }

    #[test]
    fn a_face_excluded_for_a_character_is_not_read_into_the_database() {
        let mut cache = FontCache::default();
        let tried = cached_face("Resolver Tried");
        let other = cached_face("Resolver Other");
        cache.remember_fallback_faces('あ', vec![tried.clone(), other.clone()]);

        let mut database = decode_database();
        let tried_id = cache.localize(&mut database, &tried).unwrap();

        assert_eq!(
            cache.localize_unless_excluded(&mut database, &tried, &[tried_id]),
            None
        );
        assert_eq!(
            database.len(),
            1,
            "an excluded face must not be read in again"
        );

        let chosen = cache
            .localize_unless_excluded(&mut database, &other, &[tried_id])
            .expect("a face which was not tried yet must resolve for the decode");
        assert_eq!(family_of(&database, chosen), "Resolver Other");
    }

    #[test]
    fn cached_fallback_faces_resolve_in_every_database() {
        let mut cache = FontCache::default();
        let face = cached_face("Resolver Fallback");
        cache.remember_fallback_faces('文', vec![face.clone()]);
        assert_eq!(cache.faces_of_character('文').len(), 1);
        assert!(cache.faces_of_character('漢').is_empty());

        let mut first = decode_database();
        let mut second = decode_database();
        let first_id = cache.localize(&mut first, &face).unwrap();
        let second_id = cache.localize(&mut second, &face).unwrap();

        assert_eq!(family_of(&first, first_id), "Resolver Fallback");
        assert_eq!(family_of(&second, second_id), "Resolver Fallback");
    }

    #[test]
    fn recording_the_same_face_twice_adds_one_canonical_face() {
        let mut cache = FontCache::default();
        let face = cached_face("Resolver Repeated");
        let first = cache.record(face.clone()).unwrap();
        let second = cache.record(face.clone()).unwrap();

        assert_eq!(first, second);
        assert_eq!(cache.canonical.len(), 1);
        assert_eq!(family_of(&cache.canonical, second), "Resolver Repeated");
    }
}
