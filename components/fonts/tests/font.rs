/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::fs::File;
use std::io::Read;
use std::path::PathBuf;

use app_units::Au;
use fonts::platform::font::PlatformFont;
use fonts::{
    Font, FontData, FontDescriptor, FontIdentifier, FontTemplate, FontTemplateRef,
    PlatformFontMethods, ShapingFlags, ShapingOptions,
};
use servo_url::ServoUrl;
use style::Zero;
use style::computed_values::font_optical_sizing::T as FontOpticalSizing;
use style::computed_values::font_variant_position::T as FontVariantPosition;
use style::properties::longhands::font_variant_caps::computed_value::T as FontVariantCaps;
use style::values::computed::{
    FontFeatureSettings, FontStyle, FontSynthesis, FontVariantEastAsian, FontVariantLigatures,
    FontVariantNumeric, FontWeight, FontWidth,
};
use stylo_atoms::atom;
use unicode_script::Script;

fn make_font(path: PathBuf) -> Font {
    let mut bytes = Vec::new();
    File::open(path.clone())
        .expect("Couldn't open font file!")
        .read_to_end(&mut bytes)
        .unwrap();
    let data = FontData::from_bytes(&bytes);

    let identifier = FontIdentifier::Web(ServoUrl::from_file_path(path).unwrap());
    let platform_font =
        PlatformFont::new_from_data(identifier.clone(), &data, None, false).unwrap();

    let template = FontTemplate::new(identifier, platform_font.descriptor(), None);
    let descriptor = FontDescriptor {
        weight: FontWeight::normal(),
        width: FontWidth::hundred(),
        style: FontStyle::normal(),
        variant: FontVariantCaps::Normal,
        pt_size: Au::from_px(24),
        variation_settings: vec![],
        synthesis_weight: FontSynthesis::Auto,
        optical_sizing: FontOpticalSizing::Auto,
    };
    Font::new(FontTemplateRef::new(template), descriptor, Some(data), None).unwrap()
}

#[test]
fn test_font_can_do_fast_shaping() {
    let dejavu_sans = make_font(
        [
            env!("CARGO_MANIFEST_DIR"),
            "tests",
            "support",
            "dejavu-fonts-ttf-2.37",
            "ttf",
            "DejaVuSans.ttf",
        ]
        .iter()
        .collect(),
    );

    let dejavu_sans_fast_shapeable = make_font(
        [
            env!("CARGO_MANIFEST_DIR"),
            "tests",
            "support",
            "dejavu-fonts-ttf-2.37",
            "ttf",
            "DejaVuSansNoGSUBNoGPOS.ttf",
        ]
        .iter()
        .collect(),
    );

    // Fast shaping requires a font with a kern table and no GPOS or GSUB tables.
    let shaping_options = ShapingOptions {
        letter_spacing: Au::zero(),
        word_spacing: Au::zero(),
        script: Script::Latin,
        language: atom!(""),
        language_override: None,
        flags: ShapingFlags::empty(),
        ligatures: FontVariantLigatures::NORMAL,
        numeric: FontVariantNumeric::NORMAL,
        east_asian: FontVariantEastAsian::NORMAL,
        feature_settings: FontFeatureSettings::normal(),
        position: FontVariantPosition::Normal,
        alternates: Default::default(),
    };
    assert!(!dejavu_sans.can_do_fast_shaping("WAVE", &shaping_options));
    assert!(dejavu_sans_fast_shapeable.can_do_fast_shaping("WAVE", &shaping_options));

    // Non-Latin script should never have fast shaping.
    let shaping_options = ShapingOptions {
        letter_spacing: Au::zero(),
        word_spacing: Au::zero(),
        script: Script::Cherokee,
        language: atom!(""),
        language_override: None,
        flags: ShapingFlags::empty(),
        ligatures: FontVariantLigatures::NORMAL,
        numeric: FontVariantNumeric::NORMAL,
        east_asian: FontVariantEastAsian::NORMAL,
        feature_settings: FontFeatureSettings::normal(),
        position: FontVariantPosition::Normal,
        alternates: Default::default(),
    };
    assert!(!dejavu_sans.can_do_fast_shaping("WAVE", &shaping_options));
    assert!(!dejavu_sans_fast_shapeable.can_do_fast_shaping("WAVE", &shaping_options));

    // Right-to-left text should never use fast shaping.
    let shaping_options = ShapingOptions {
        letter_spacing: Au::zero(),
        word_spacing: Au::zero(),
        script: Script::Latin,
        language: atom!(""),
        language_override: None,
        flags: ShapingFlags::RTL_FLAG,
        ligatures: FontVariantLigatures::NORMAL,
        numeric: FontVariantNumeric::NORMAL,
        east_asian: FontVariantEastAsian::NORMAL,
        feature_settings: FontFeatureSettings::normal(),
        position: FontVariantPosition::Normal,
        alternates: Default::default(),
    };
    assert!(!dejavu_sans.can_do_fast_shaping("WAVE", &shaping_options));
    assert!(!dejavu_sans_fast_shapeable.can_do_fast_shaping("WAVE", &shaping_options));
}

#[test]
fn test_shape_text_by_words() {
    // No GSUB or GPOS, so the space glyph is in no layout lookup, and non-ASCII text goes
    // through HarfBuzz one word at a time.
    let font = make_font(
        [
            env!("CARGO_MANIFEST_DIR"),
            "tests",
            "support",
            "dejavu-fonts-ttf-2.37",
            "ttf",
            "DejaVuSansNoGSUBNoGPOS.ttf",
        ]
        .iter()
        .collect(),
    );
    let options = ShapingOptions {
        letter_spacing: Au::zero(),
        word_spacing: Au::from_px(3),
        script: Script::Latin,
        language: atom!(""),
        language_override: None,
        flags: ShapingFlags::empty(),
        ligatures: FontVariantLigatures::NORMAL,
        numeric: FontVariantNumeric::NORMAL,
        east_asian: FontVariantEastAsian::NORMAL,
        feature_settings: FontFeatureSettings::normal(),
        position: FontVariantPosition::Normal,
        alternates: Default::default(),
    };
    let glyphs = |text: &str| {
        let shaped = font.shape_text(text, &options);
        let glyphs: Vec<_> = shaped
            .glyphs()
            .map(|glyph| (glyph.id(), glyph.advance(), glyph.character_count()))
            .collect();
        (glyphs, shaped.character_count())
    };

    for text in ["héllo wörld, héllo wörld", "  héllo  wörld  ", "wörld héllo wörld "] {
        let (mut expected, mut count) = (vec![], Default::default());
        for word in text.split_inclusive(' ') {
            for piece in [word.trim_end_matches(' '), &word[word.trim_end_matches(' ').len()..]] {
                if !piece.is_empty() {
                    let (piece_glyphs, piece_count) = glyphs(piece);
                    expected.extend(piece_glyphs);
                    count += piece_count;
                }
            }
        }
        // Twice: the second time the words come from the cache.
        for _ in 0..2 {
            assert_eq!(glyphs(text), (expected.clone(), count), "{text:?}");
        }
    }
}
