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

/// A font file and the index of a face in it.
type FontSource = (Arc<FontData>, u32);

/// Used to dynamically query fonts used in SVGs and insert them into the fontDB used when rasterizing.
///
/// usvg hands every parse its own copy of the (initially empty) database, so a face ID from
/// one parse means nothing (or another face) in the next one. The caches keep the font data
/// instead, and [`face_id`] loads it into the database at hand when it is not there yet.
/// Caching IDs dropped all text from an SVG parsed after another one with the same fonts,
/// such as an inline `<svg>` that is serialized again after a change.
#[derive(MallocSizeOf)]
pub struct SvgFontResolver {
    #[ignore_malloc_size_of = "Font data is owned by the FontContext"]
    font_id_cache: Mutex<FxHashMap<Font, FontSource>>,
    #[ignore_malloc_size_of = "Font data is owned by the FontContext"]
    fallback_id_cache: Mutex<FxHashMap<char, Vec<FontSource>>>,
    #[conditional_malloc_size_of]
    context: Arc<FontContext>,
}

impl SvgFontResolver {
    pub(crate) fn new(context: Arc<FontContext>) -> Self {
        Self {
            font_id_cache: Mutex::new(FxHashMap::default()),
            fallback_id_cache: Mutex::new(FxHashMap::default()),
            context,
        }
    }

    /// Insert the font into the database in [`SvgFontResolver`] and into the cache.
    fn insert_into_database(
        &self,
        font: &Font,
        database: &mut Arc<fontdb::Database>,
    ) -> Option<fontdb::ID> {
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
            let source = (Arc::new(data_and_index.data.clone()), data_and_index.index);
            if let Some(id) = face_id(&source, database) {
                self.font_id_cache
                    .lock()
                    .unwrap()
                    .insert(font.clone(), source);
                return Some(id);
            }
        }

        None
    }
}

/// The ID of the face in `database`, loading its font file into it first if needed.
fn face_id(source: &FontSource, database: &mut Arc<fontdb::Database>) -> Option<fontdb::ID> {
    let (data, index) = source;
    let loaded = database.faces().find(|face| {
        face.index == *index &&
            matches!(&face.source, fontdb::Source::Binary(binary)
                if std::ptr::addr_eq(Arc::as_ptr(binary), Arc::as_ptr(data)))
    });
    if let Some(face) = loaded {
        return Some(face.id);
    }
    Arc::make_mut(database)
        .load_font_source(fontdb::Source::Binary(data.clone()))
        .get(*index as usize)
        .copied()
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
        let cached = self.font_id_cache.lock().unwrap().get(font).cloned();
        if let Some(id) = cached.and_then(|source| face_id(&source, database)) {
            return Some(id);
        }
        self.insert_into_database(font, database)
    }

    fn resolve_fallback(
        &self,
        character: char,
        excluded: &[fontdb::ID],
        database: &mut Arc<fontdb::Database>,
    ) -> Option<fontdb::ID> {
        let cached = self
            .fallback_id_cache
            .lock()
            .unwrap()
            .get(&character)
            .cloned()
            .unwrap_or_default();
        if let Some(id) = cached
            .iter()
            .filter_map(|source| face_id(source, database))
            .find(|id| !excluded.contains(id))
        {
            return Some(id);
        }
        let fallback_options =
            FallbackFontSelectionOptions::new(character, None, Language::UNKNOWN);

        for family in fallback_font_families(fallback_options) {
            let family = FontFamilyDescriptor::new(
                SingleFontFamily::FamilyName(FamilyName {
                    name: family.into(),
                    syntax: FontFamilyNameSyntax::Quoted,
                }),
                FontSearchScope::Any,
            );
            let fallback_descriptor = fallback_descriptor();

            let font_templates = self
                .context
                .matching_templates(&fallback_descriptor, &family);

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
                let source = (Arc::new(data_and_index.data.clone()), data_and_index.index);
                let Some(id) = face_id(&source, database) else {
                    continue;
                };

                if excluded.contains(&id) {
                    continue;
                }

                self.fallback_id_cache
                    .lock()
                    .unwrap()
                    .entry(character)
                    .or_default()
                    .push(source);
                return Some(id);
            }
        }
        None
    }
}
