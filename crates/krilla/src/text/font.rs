use std::fmt::{Debug, Formatter};
use std::hash::{Hash, Hasher};
use std::ops::Deref;
use std::sync::Arc;

#[cfg(feature = "simple-text")]
use harfrust::{Shaper, ShaperData, ShaperInstance};
#[cfg(feature = "raster-images")]
use skrifa::bitmap::BitmapFormat;
use skrifa::instance::{Location, LocationRef, Size};
use skrifa::metrics::GlyphMetrics;
use skrifa::raw::types::NameId;
use skrifa::raw::TableProvider;
use skrifa::{FontRef, MetadataProvider, OutlineGlyphCollection};
use tiny_skia_path::FiniteF32;
use yoke::{Yoke, Yokeable};

use crate::geom::Rect;
use crate::text::GlyphId;
use crate::util::Prehashed;
use crate::Data;

/// One of the 14 standard type 1 fonts (PDF 1.0-1.7).
#[derive(Copy, Clone, Debug, Hash, Eq, PartialEq)]
pub enum StandardFont {
    /// Courier.
    Courier,
    /// Courier-Bold.
    CourierBold,
    /// Courier-BoldOblique.
    CourierBoldOblique,
    /// Courier-Oblique.
    CourierOblique,
    /// Helvetica.
    Helvetica,
    /// Helvetica-Bold.
    HelveticaBold,
    /// Helvetica-BoldOblique.
    HelveticaBoldOblique,
    /// Helvetica-Oblique.
    HelveticaOblique,
    /// Symbol.
    Symbol,
    /// Times-Bold.
    TimesBold,
    /// Times-BoldItalic.
    TimesBoldItalic,
    /// Times-Italic.
    TimesItalic,
    /// Times-Roman.
    TimesRoman,
    /// ZapfDingbats.
    ZapfDingbats,
}

impl StandardFont {
    pub(crate) const ALL: [Self; 14] = [
        Self::Courier,
        Self::CourierBold,
        Self::CourierBoldOblique,
        Self::CourierOblique,
        Self::Helvetica,
        Self::HelveticaBold,
        Self::HelveticaBoldOblique,
        Self::HelveticaOblique,
        Self::Symbol,
        Self::TimesBold,
        Self::TimesBoldItalic,
        Self::TimesItalic,
        Self::TimesRoman,
        Self::ZapfDingbats,
    ];

    pub(crate) fn base_font(&self) -> &'static str {
        match self {
            Self::Courier => "Courier",
            Self::CourierBold => "Courier-Bold",
            Self::CourierBoldOblique => "Courier-BoldOblique",
            Self::CourierOblique => "Courier-Oblique",
            Self::Helvetica => "Helvetica",
            Self::HelveticaBold => "Helvetica-Bold",
            Self::HelveticaBoldOblique => "Helvetica-BoldOblique",
            Self::HelveticaOblique => "Helvetica-Oblique",
            Self::Symbol => "Symbol",
            Self::TimesBold => "Times-Bold",
            Self::TimesBoldItalic => "Times-BoldItalic",
            Self::TimesItalic => "Times-Italic",
            Self::TimesRoman => "Times-Roman",
            Self::ZapfDingbats => "ZapfDingbats",
        }
    }

    pub(crate) fn encoding(&self) -> Option<&'static str> {
        match self {
            StandardFont::Symbol | StandardFont::ZapfDingbats => None,
            _ => Some("WinAnsiEncoding"),
        }
    }
}

/// How to handle a font whose `OS/2.fsType & 0xF == 2` indicates restricted embedding.
///
/// This only controls how krilla writes font data. It does not determine whether
/// your font license permits embedding or converting glyph outlines.
#[derive(Debug, Copy, Clone, Default, Eq, PartialEq, Hash)]
pub enum RestrictedFontPolicy {
    /// Follow the configured validators. Native embedding is allowed without a
    /// validator. With PDF/A or PDF/UA validation, it produces a
    /// [`ValidationError::RestrictedLicense`]. Relaxed export reports that
    /// violation and omits the affected conformance identification.
    ///
    /// [`ValidationError::RestrictedLicense`]: crate::configure::ValidationError::RestrictedLicense
    #[default]
    FollowValidation,
    /// Fail if krilla would embed the restricted font's native program, even
    /// without a validator or when using [`Document::finish_relaxed`]. Loading
    /// the font, leaving it unused, and drawing its outlines are still allowed.
    ///
    /// [`Document::finish_relaxed`]: crate::Document::finish_relaxed
    RejectNativeEmbedding,
    /// Convert restricted fonts' outline glyphs to Type 3, independently of the
    /// configured validators. See [`Font::with_type3`] for rendering behavior.
    ConvertToType3,
}

/// An OpenType font. Can be a TrueType, OpenType font or a TrueType collection.
/// It holds a reference to the underlying data as well as some basic information
/// about the font.
///
/// Cloning and hashing this type is cheap.
#[derive(Clone, Eq, PartialEq)]
pub struct Font {
    inner: Arc<Prehashed<Repr>>,
    force_type3: bool,
    restricted_font_policy: RestrictedFontPolicy,
}

impl Hash for Font {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.inner.hash(state);
        // Keep default font hashes (and subset names) stable while separating
        // Type 3 instances in font and resource caches.
        if self.force_type3 {
            true.hash(state);
        }
        if self.restricted_font_policy != RestrictedFontPolicy::FollowValidation {
            self.restricted_font_policy.hash(state);
        }
    }
}

impl Font {
    /// Create a new font from some data. If you want to create a variable font at a specific
    /// location, use [`Font::new_variable`] instead.
    ///
    /// The `index` indicates the index that should be
    /// associated with this font for TrueType collections, otherwise this value should be
    /// set to 0.
    ///
    /// Returns `None` if the index is invalid or the font couldn't be read.
    pub fn new(data: Data, index: u32) -> Option<Self> {
        Self::new_variable(data, index, &[])
    }

    /// Like [`Font::new`], creates a new font from some data, but allows you to specify
    /// variation coordinates in case the font is variable.
    pub fn new_variable(data: Data, index: u32, variation_coords: &[(Tag, f32)]) -> Option<Self> {
        let font_ref = FontRef::from_index(data.as_ref(), index).ok()?;
        let font_info = FontInfo::new(&font_ref, variation_coords)?;

        Font::new_with_info(data.clone(), &font_ref, Arc::new(font_info))
    }

    #[cfg_attr(not(feature = "simple-text"), allow(unused_variables))]
    pub(crate) fn new_with_info(
        data: Data,
        font_ref: &FontRef<'_>,
        font_info: Arc<FontInfo>,
    ) -> Option<Self> {
        #[cfg(feature = "simple-text")]
        let (shaper_data, shaper_instance) = {
            let shaper_data = ShaperData::new(font_ref);
            let shaper_instance = ShaperInstance::from_variations(
                font_ref,
                font_info
                    .var_coords
                    .iter()
                    .map(|variation| (harfrust::Tag::new(variation.0.get()), variation.1.get())),
            );
            (shaper_data, shaper_instance)
        };

        let yoke_data = YokeData {
            data: data.0.clone(),
            location: font_info.location.clone(),
            #[cfg(feature = "simple-text")]
            shaper_data,
            #[cfg(feature = "simple-text")]
            shaper_instance,
        };

        let font_ref_yoke = Yoke::<FontRefYoke<'static>, Box<YokeData>>::attach_to_cart(
            Box::new(yoke_data),
            |data| {
                let font_ref =
                    FontRef::from_index(data.data.as_ref().as_ref(), font_info.index).unwrap();
                FontRefYoke {
                    font_ref: font_ref.clone(),
                    glyph_metrics: font_ref.glyph_metrics(Size::unscaled(), &data.location),
                    outline_glyphs: font_ref.outline_glyphs(),
                    #[cfg(feature = "simple-text")]
                    shaper: data
                        .shaper_data
                        .shaper(&font_ref)
                        .instance(Some(&data.shaper_instance))
                        .build(),
                }
            },
        );

        Some(Font {
            inner: Arc::new(Prehashed::new(Repr {
                font_data: data,
                font_ref_yoke,
                font_info,
            })),
            force_type3: false,
            restricted_font_policy: RestrictedFontPolicy::default(),
        })
    }

    /// Convert this font's TrueType and CFF outline glyphs to Type 3 fonts instead of embedding
    /// their font programs. Defaults to `false`.
    ///
    /// Filled glyphs inherit the current color, including grayscale, RGB, CMYK,
    /// and Separation colors, and retain their Unicode mappings. Color glyphs
    /// keep their existing rendering behavior. Font hinting is not preserved.
    ///
    /// Gradients, patterns, and stroked text are drawn as paths because support
    /// for these paints on Type 3 text varies between PDF viewers. Those paths
    /// carry replacement text through `ActualText`. Search and selection require
    /// a viewer that supports `ActualText` on graphics; Poppler does not.
    /// Explicitly outlined text is unaffected.
    ///
    /// The setting belongs to the returned font. Other clones keep their existing
    /// setting, so the same font data can use both embedding modes in one document.
    pub fn with_type3(mut self, enabled: bool) -> Self {
        self.force_type3 = enabled;
        self
    }

    /// Set the policy for native embedding of restricted fonts.
    ///
    /// Defaults to [`RestrictedFontPolicy::FollowValidation`]. The policy belongs
    /// to the returned font; other clones keep their existing policy. An explicit
    /// [`Self::with_type3(true)`](Self::with_type3) still converts all outline
    /// glyphs, regardless of this policy, so no native embedding is attempted.
    pub fn with_restricted_font_policy(mut self, policy: RestrictedFontPolicy) -> Self {
        self.restricted_font_policy = policy;
        self
    }

    /// Enable Type 3 conversion if this font has restricted embedding permissions.
    ///
    /// This uses the same `OS/2.fsType & 0xF == 2` check as font embedding
    /// validation. Equivalent to setting [`RestrictedFontPolicy::ConvertToType3`].
    /// Other permission flags, or a missing `OS/2` table, do not trigger conversion.
    /// An explicit [`Self::with_type3`] opt-in is preserved.
    /// See [`Self::with_type3`] for rendering behavior and limitations.
    pub fn with_type3_if_restricted(self) -> Self {
        self.with_restricted_font_policy(RestrictedFontPolicy::ConvertToType3)
    }

    pub(crate) fn rejects_native_embedding(&self) -> bool {
        self.restricted_font_policy == RestrictedFontPolicy::RejectNativeEmbedding
            && self.has_restricted_license()
    }

    pub(crate) fn has_restricted_license(&self) -> bool {
        // The embedding permission bits are intended to be mutually exclusive.
        // For fonts with multiple bits set, use the least restrictive permission:
        // restricted embedding applies only when the permission subfield is 2.
        // Mask the subfield so unrelated flags do not change this decision.
        self.font_ref()
            .os2()
            .is_ok_and(|os2| os2.fs_type() & 0xF == 2)
    }

    pub(crate) fn force_type3(&self) -> bool {
        self.force_type3
            || (self.restricted_font_policy == RestrictedFontPolicy::ConvertToType3
                && self.has_restricted_license())
    }

    pub(crate) fn postscript_name(&self) -> Option<&str> {
        self.inner.font_info.postscript_name.as_deref()
    }

    #[cfg(feature = "raster-images")]
    pub(crate) fn is_apple_color_emoji(&self) -> bool {
        self.inner.font_info.is_apple_color_emoji
    }

    /// Return the index of the font.
    pub(crate) fn index(&self) -> u32 {
        self.font_info().index
    }

    pub(crate) fn font_info(&self) -> Arc<FontInfo> {
        self.inner.font_info.clone()
    }

    pub(crate) fn variation_coordinates(&self) -> &[(Tag, FiniteF32)] {
        &self.inner.font_info.var_coords
    }

    pub(crate) fn cap_height(&self) -> Option<f32> {
        self.inner.font_info.cap_height.map(|n| n.get())
    }

    pub(crate) fn ascent(&self) -> f32 {
        self.inner.font_info.ascent.get()
    }

    pub(crate) fn weight(&self) -> f32 {
        self.inner.font_info.weight.get()
    }

    pub(crate) fn stretch(&self) -> f32 {
        self.inner.font_info.stretch.get()
    }

    pub(crate) fn descent(&self) -> f32 {
        self.inner.font_info.descent.get()
    }

    pub(crate) fn num_glyphs(&self) -> u32 {
        self.inner.font_info.num_glyphs
    }

    pub(crate) fn is_monospaced(&self) -> bool {
        self.inner.font_info.is_monospaced
    }

    pub(crate) fn italic_angle(&self) -> f32 {
        self.inner.font_info.italic_angle.get()
    }

    /// The units per em of the font.
    pub fn units_per_em(&self) -> f32 {
        self.inner.font_info.units_per_em as f32
    }

    pub(crate) fn bbox(&self) -> Rect {
        self.inner.font_info.global_bbox
    }

    pub(crate) fn location_ref(&self) -> LocationRef<'_> {
        (&self.inner.font_info.location).into()
    }

    pub(crate) fn font_ref(&self) -> &FontRef<'_> {
        &self.inner.font_ref_yoke.get().font_ref
    }

    #[cfg(feature = "simple-text")]
    pub(crate) fn shaper(&self) -> &Shaper<'_> {
        &self.inner.font_ref_yoke.get().shaper
    }

    pub(crate) fn glyph_metrics(&self) -> &GlyphMetrics<'_> {
        &self.inner.font_ref_yoke.get().glyph_metrics
    }

    pub(crate) fn outline_glyphs(&self) -> &OutlineGlyphCollection<'_> {
        &self.inner.font_ref_yoke.get().outline_glyphs
    }

    pub(crate) fn font_data(&self) -> Data {
        self.inner.font_data.clone()
    }

    #[inline]
    pub(crate) fn advance_width(&self, glyph_id: GlyphId) -> Option<f32> {
        self.glyph_metrics().advance_width(glyph_id.to_skrifa())
    }
}

/// A 4-byte OpenType tag.
#[derive(Copy, Debug, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Tag([u8; 4]);

impl Tag {
    /// Create a new tag.
    pub fn new(tag: &[u8; 4]) -> Self {
        Self(*tag)
    }

    /// Try to create a new tag from a string.
    ///
    /// Return `None` if the string is not 4 bytes in size.
    pub fn try_from_str(s: &str) -> Option<Self> {
        let tag: [u8; 4] = s.as_bytes().try_into().ok()?;

        Some(Self(tag))
    }

    /// Return the value of the tag.
    pub fn get(&self) -> &[u8; 4] {
        &self.0
    }
}

impl Debug for Font {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Font")
            .field("postscript_name", &self.postscript_name())
            .field("index", &self.index())
            .field("force_type3", &self.force_type3)
            .field("restricted_font_policy", &self.restricted_font_policy)
            .finish_non_exhaustive()
    }
}

struct YokeData {
    data: Arc<dyn AsRef<[u8]> + Send + Sync>,
    location: Location,
    #[cfg(feature = "simple-text")]
    shaper_data: ShaperData,
    #[cfg(feature = "simple-text")]
    shaper_instance: ShaperInstance,
}

impl Deref for YokeData {
    type Target = YokeData;

    fn deref(&self) -> &Self::Target {
        self
    }
}

/// `FontInfo` holds basic information about the font which is necessary
/// to distinguish a `Font` object from others. The `Hash` implementation
/// of the underlying font data depends on its `FontInfo` object. The reason
/// we do this is to avoid hashing the whole font, which can be dozens of megabytes.
/// Instead, we parse the most basic information as well as additional distinguishing
/// information, such as the font name and the checksum, and has this instead.
/// This is much faster, and since we also include the checksum, the odds of two
/// different fonts ending up with the same hash is pretty much zero.
#[derive(Debug, Hash, Eq, PartialEq)]
pub(crate) struct FontInfo {
    index: u32,
    checksum: u32,
    data_len: usize,
    // `location` is derived from `var_coords`, but we need to store `var_coords` it explicitly
    // so we can later pass it to the subsetter.
    var_coords: Vec<(Tag, FiniteF32)>,
    location: Location,
    units_per_em: u16,
    global_bbox: Rect,
    num_glyphs: u32,
    postscript_name: Option<String>,
    #[cfg(feature = "raster-images")]
    is_apple_color_emoji: bool,
    ascent: FiniteF32,
    descent: FiniteF32,
    cap_height: Option<FiniteF32>,
    is_monospaced: bool,
    italic_angle: FiniteF32,
    weight: FiniteF32,
    has_glyf: bool,
    has_cff: bool,
    has_cff2: bool,
    stretch: FiniteF32,
}

struct Repr {
    font_info: Arc<FontInfo>,
    font_data: Data,
    font_ref_yoke: Yoke<FontRefYoke<'static>, Box<YokeData>>,
}

impl Hash for Repr {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // We assume that if the font info is distinct, the font itself is distinct as well. This
        // doesn't have to be the case: while the font does have a checksum, it's "only" a
        // u32. The proper way would be to hash the whole font data, but this is just too expensive.
        // However, the odds of the checksum AND all font metrics (including font name) being the same
        // with the font being different is diminishingly low.
        self.font_info.hash(state);
    }
}

impl FontInfo {
    pub(crate) fn new(font_ref: &FontRef<'_>, var_coords: &[(Tag, f32)]) -> Option<Self> {
        let index = font_ref.ttc_index().unwrap_or_default();
        let location = font_ref.axes().location(
            var_coords
                .iter()
                .map(|i| (skrifa::Tag::new(i.0.get()), i.1)),
        );
        let data_len = font_ref.data().len();
        let checksum = font_ref.head().ok()?.checksum_adjustment();
        let num_glyphs = font_ref.glyph_names().num_glyphs();

        let metrics = font_ref.metrics(Size::unscaled(), &location);
        let os_2 = font_ref.os2().ok();
        let ascent = FiniteF32::new(
            os_2.as_ref()
                .map(|s| s.s_typo_ascender() as f32)
                .unwrap_or(metrics.ascent),
        )?;
        let descent = FiniteF32::new(
            os_2.as_ref()
                .map(|s| s.s_typo_descender() as f32)
                .unwrap_or(metrics.descent),
        )?;
        let is_monospaced = metrics.is_monospace;
        let cap_height = metrics.cap_height.map(|n| FiniteF32::new(n).unwrap());
        let italic_angle = FiniteF32::new(metrics.italic_angle).unwrap();
        let weight = FiniteF32::new(font_ref.attributes().weight.value())?;
        let stretch = FiniteF32::new(font_ref.attributes().stretch.ratio())?;
        let units_per_em = metrics.units_per_em;

        let global_bbox = metrics
            .bounds
            .and_then(|b| Rect::from_ltrb(b.x_min, b.y_min, b.x_max, b.y_max))
            .unwrap_or(Rect::from_xywh(
                0.0,
                0.0,
                units_per_em as f32,
                units_per_em as f32,
            )?);

        let postscript_name = {
            if let Ok(name) = font_ref.name() {
                name.name_record().iter().find_map(|n| {
                    if n.name_id.get() == NameId::POSTSCRIPT_NAME {
                        if let Ok(string) = n.string(name.string_data()) {
                            return Some(string.to_string());
                        }
                    }

                    None
                })
            } else {
                None
            }
        };
        #[cfg(feature = "raster-images")]
        let is_apple_color_emoji = font_ref.bitmap_strikes().format() == Some(BitmapFormat::Sbix)
            && font_ref
                .localized_strings(skrifa::string::StringId::POSTSCRIPT_NAME)
                .any(|name| name.chars().eq("AppleColorEmoji".chars()));

        let has_glyf = font_ref.glyf().is_ok();
        let has_cff = font_ref.cff().is_ok();
        let has_cff2 = font_ref.cff2().is_ok();

        Some(FontInfo {
            index,
            data_len,
            checksum,
            var_coords: var_coords
                .iter()
                .map(|v| (v.0, FiniteF32::new(v.1).unwrap_or_default()))
                .collect(),
            location,
            num_glyphs,
            units_per_em,
            postscript_name,
            #[cfg(feature = "raster-images")]
            is_apple_color_emoji,
            ascent,
            cap_height,
            has_glyf,
            has_cff,
            has_cff2,
            descent,
            is_monospaced,
            weight,
            stretch,
            italic_angle,
            global_bbox,
        })
    }

    pub(crate) fn can_be_cid_font(&self) -> bool {
        self.has_cff || self.has_glyf || self.has_cff2
    }
}

/// A yoke so that we can attach a `FontRef` object to the corresponding `Font`,
/// without running into lifetime issues.
#[derive(Yokeable, Clone)]
struct FontRefYoke<'a> {
    pub font_ref: FontRef<'a>,
    pub glyph_metrics: GlyphMetrics<'a>,
    pub outline_glyphs: OutlineGlyphCollection<'a>,
    #[cfg(feature = "simple-text")]
    pub shaper: Shaper<'a>,
}
