/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use app_units::Au;
use euclid::{Size2D, Vector2D};
use style::computed_values::background_attachment::SingleComputedValue as BackgroundAttachment;
use style::computed_values::background_blend_mode::SingleComputedValue as BackgroundBlendMode;
use style::computed_values::background_clip::single_value::T as Clip;
use style::computed_values::background_origin::single_value::T as Origin;
use style::properties::ComputedValues;
use style::values::computed::LengthPercentage;
use style::values::computed::background::BackgroundSize as Size;
use style::values::computed::image::Image as ComputedImage;
use style::values::specified::background::{
    BackgroundRepeat as RepeatXY, BackgroundRepeatKeyword as Repeat,
};
use webrender_api::{self as wr, units};
use wr::ClipChainId;

use super::gradient;
use crate::display_list::{DisplayListBuilder, TraversalState, rgba};
use crate::replaced::NaturalSizes;

pub(super) struct BackgroundLayer {
    pub common: wr::CommonItemProperties,
    pub bounds: units::LayoutRect,
    pub tile_size: units::LayoutSize,
    pub tile_spacing: units::LayoutSize,
    pub repeat: bool,
    pub blend_mode: BackgroundBlendMode,
}

#[derive(Debug)]
struct Layout1DResult {
    repeat: bool,
    bounds_origin: f32,
    bounds_size: f32,
    tile_spacing: f32,
}

pub(crate) fn get_cyclic<T>(values: &[T], layer_index: usize) -> &T {
    &values[layer_index % values.len()]
}

pub(super) struct BackgroundPainter<'a> {
    pub style: &'a ComputedValues,
    pub positioning_area_override: Option<units::LayoutRect>,
    pub painting_area_override: Option<units::LayoutRect>,
    /// Lay out from the `mask-*` properties, which have the types and meanings of `background-*`.
    pub mask: bool,
}

impl<'a> BackgroundPainter<'a> {
    /// Get the painting area for this background, which is the actual rectangle in the
    /// current coordinate system that the background will be painted.
    pub(super) fn painting_area(
        &self,
        fragment_builder: &'a super::BuilderForBoxFragment,
        builder: &mut super::DisplayListBuilder,
        layer_index: usize,
    ) -> units::LayoutRect {
        let fb = fragment_builder;
        if let Some(painting_area_override) = self.painting_area_override.as_ref() {
            return *painting_area_override;
        }
        if self.positioning_area_override.is_some() {
            return fb.border_rect;
        }

        let background = self.style.get_background();
        if &BackgroundAttachment::Fixed
            == get_cyclic(&background.background_attachment.0, layer_index)
        {
            return builder.paint_info.viewport_details.layout_size().into();
        }

        match get_cyclic(&background.background_clip.0, layer_index) {
            Clip::ContentBox => *fragment_builder.content_rect(),
            Clip::PaddingBox => *fragment_builder.padding_rect(),
            Clip::BorderBox | Clip::BorderArea | Clip::Text => fragment_builder.border_rect,
        }
    }

    fn clip(
        &self,
        fragment_builder: &'a super::BuilderForBoxFragment,
        builder: &mut DisplayListBuilder,
        state: &TraversalState,
        layer_index: usize,
    ) -> Option<ClipChainId> {
        if self.painting_area_override.is_some() {
            return None;
        }

        if self.positioning_area_override.is_some() {
            return fragment_builder.border_edge_clip(builder, state, false);
        }

        // The 'backgound-clip' property maps directly to `clip_rect` in `CommonItemProperties`:
        let background = self.style.get_background();
        let force_clip_creation = get_cyclic(&background.background_attachment.0, layer_index)
            == &BackgroundAttachment::Fixed;
        match get_cyclic(&background.background_clip.0, layer_index) {
            Clip::ContentBox => {
                fragment_builder.content_edge_clip(builder, state, force_clip_creation)
            },
            Clip::PaddingBox => {
                fragment_builder.padding_edge_clip(builder, state, force_clip_creation)
            },
            Clip::BorderBox => {
                fragment_builder.border_edge_clip(builder, state, force_clip_creation)
            },
            // A `border-area` background is clipped to the border shape, which the border edge
            // clip already is. A `text` background is never painted as a box rectangle at all:
            // see [`TextBackgroundClip`] and `BuilderForBoxFragment::build_background_image`.
            Clip::BorderArea | Clip::Text => {
                fragment_builder.border_edge_clip(builder, state, force_clip_creation)
            },
        }
    }

    /// Get the [`wr::CommonItemProperties`] for this background. This includes any clipping
    /// established by border radii as well as special clipping and spatial node assignment
    /// necessary for `background-attachment`.
    pub(super) fn common_properties(
        &self,
        fragment_builder: &'a super::BuilderForBoxFragment,
        builder: &mut super::DisplayListBuilder,
        state: &TraversalState,
        layer_index: usize,
        painting_area: units::LayoutRect,
    ) -> wr::CommonItemProperties {
        let clip = self.clip(fragment_builder, builder, state, layer_index);
        let style = fragment_builder.fragment.style();
        let mut common = builder.common_properties(state, painting_area, style);
        if let Some(clip_chain_id) = clip {
            common.clip_chain_id = clip_chain_id;
        }
        if &BackgroundAttachment::Fixed
            == get_cyclic(&style.get_background().background_attachment.0, layer_index)
        {
            common.spatial_id = builder.spatial_id(builder.current_reference_frame_scroll_node_id);
        }
        common
    }

    /// Get the positioning area of the background which is the rectangle that defines where
    /// the origin of the background content is, regardless of where the background is actual
    /// painted.
    pub(super) fn positioning_area(
        &self,
        fragment_builder: &'a super::BuilderForBoxFragment,
        builder: &mut super::DisplayListBuilder,
        layer_index: usize,
    ) -> units::LayoutRect {
        if let Some(positioning_area_override) = self.positioning_area_override {
            return positioning_area_override;
        }

        match get_cyclic(
            &self.style.get_background().background_attachment.0,
            layer_index,
        ) {
            BackgroundAttachment::Scroll => match get_cyclic(
                &self.style.get_background().background_origin.0,
                layer_index,
            ) {
                Origin::ContentBox => *fragment_builder.content_rect(),
                Origin::PaddingBox => *fragment_builder.padding_rect(),
                Origin::BorderBox => fragment_builder.border_rect,
            },
            BackgroundAttachment::Fixed => builder.paint_info.viewport_details.layout_size().into(),
        }
    }

    /// Whether the layer at `layer_index` has `background-clip: text`, which means it must not be
    /// painted as a box rectangle but sampled into the glyphs of the box's text instead. See
    /// [`text_background_clip`].
    ///
    /// The `mask-*` properties share their types with `background-*`, but have no `text` meaning
    /// of their own here, so a mask painter never reports a text clip.
    pub(super) fn layer_clips_to_text(&self, layer_index: usize) -> bool {
        !self.mask && is_text_clip(&self.style.get_background().background_clip.0, layer_index)
    }
}

/// Whether the `background-clip` of the layer at `layer_index` is `text`, cycling over the list
/// the way the `background` shorthand layers do.
fn is_text_clip(clips: &[Clip], layer_index: usize) -> bool {
    !clips.is_empty() && matches!(get_cyclic(clips, layer_index), Clip::Text)
}

/// A box's `background-clip: text` painting, resolved into concrete colors so that it can be
/// sampled at each glyph position. This is how LucinaNet paints a gradient into text: WebRender
/// has no way to use a glyph run as a clip, and the primitive that would be needed for it is
/// also what makes `background-clip: text` expensive to paint elsewhere.
///
/// Sampling is an approximation in one respect: the background is evaluated at the glyph origin,
/// so a single glyph of a large font shows one color rather than a stretch of the gradient.
#[derive(Clone, Debug)]
pub(crate) struct TextBackgroundClip {
    /// The border box of the element that owns the background, in layout space. `background-clip:
    /// text` makes it both the painting area and the positioning area.
    bounds: units::LayoutRect,
    /// The layers to paint, bottom-up: the `background-color` first, when it is clipped to text.
    layers: Vec<TextBackgroundLayer>,
}

#[derive(Clone, Debug)]
enum TextBackgroundLayer {
    Solid(wr::ColorF),
    Gradient(gradient::SampledGradient),
}

impl TextBackgroundClip {
    /// The color of this background at `point`, in layout space, with the text's own fill color
    /// `fill` composited over it. A fully transparent `fill`, as written by `color: transparent`
    /// or `-webkit-text-fill-color: transparent`, leaves the background color showing.
    pub(crate) fn color_at(&self, point: units::LayoutPoint, fill: wr::ColorF) -> wr::ColorF {
        let local = point - self.bounds.min.to_vector();
        let mut background = wr::ColorF::TRANSPARENT;
        for layer in self.layers.iter() {
            let color = match layer {
                TextBackgroundLayer::Solid(color) => *color,
                TextBackgroundLayer::Gradient(gradient) => gradient.sample(local),
            };
            background = composite(color, background);
        }
        composite(fill, background)
    }
}

/// Resolve the `background-clip: text` layers of `style`, painted within `bounds`, for text
/// descendants of that box. Returns `None` when no layer of the background is clipped to text.
pub(crate) fn text_background_clip(
    style: &ComputedValues,
    bounds: units::LayoutRect,
) -> Option<TextBackgroundClip> {
    let background = style.get_background();
    let clips = &background.background_clip.0;
    let images = &background.background_image.0;
    if clips.is_empty() || images.is_empty() {
        return None;
    }

    // Top layer first, matching the order of the property lists.
    let mut painted = Vec::new();
    for (index, image) in images.iter().enumerate() {
        if !is_text_clip(clips, index) {
            continue;
        }
        match image {
            ComputedImage::Gradient(specified) => {
                if let Some(gradient) = gradient::sample_for_text(style, specified, bounds.size()) {
                    painted.push(TextBackgroundLayer::Gradient(gradient));
                }
            },
            // `background-image: <color>` paints uniformly, so it needs no sampling.
            ComputedImage::Image(color) => {
                painted.push(TextBackgroundLayer::Solid(rgba(style.resolve_color(color))));
            },
            _ => {},
        }
    }

    // https://drafts.csswg.org/css-backgrounds/#background-color
    // > The background color is clipped according to the background-clip value associated with
    // > the bottom-most background image layer.
    let bottom_most_layer = images.len() - 1;
    let background_color = if is_text_clip(clips, bottom_most_layer) {
        let color = rgba(style.resolve_color(&background.background_color));
        (color.a > 0.0).then_some(color)
    } else {
        None
    };

    if painted.is_empty() && background_color.is_none() {
        return None;
    }

    painted.reverse();
    if let Some(color) = background_color {
        painted.insert(0, TextBackgroundLayer::Solid(color));
    }
    Some(TextBackgroundClip {
        bounds,
        layers: painted,
    })
}

/// `source` over `destination`, both with straight (non-premultiplied) alpha.
fn composite(source: wr::ColorF, destination: wr::ColorF) -> wr::ColorF {
    let alpha = source.a + destination.a * (1.0 - source.a);
    if alpha <= 0.0 {
        return wr::ColorF::TRANSPARENT;
    }
    let destination_weight = destination.a * (1.0 - source.a);
    let channel = |source_channel: f32, destination_channel: f32| {
        ((source_channel * source.a + destination_channel * destination_weight) / alpha)
            .clamp(0.0, 1.0)
    };
    wr::ColorF {
        r: channel(source.r, destination.r),
        g: channel(source.g, destination.g),
        b: channel(source.b, destination.b),
        a: alpha.clamp(0.0, 1.0),
    }
}

pub(super) fn layout_layer(
    fragment_builder: &super::BuilderForBoxFragment,
    painter: &BackgroundPainter,
    builder: &mut DisplayListBuilder,
    state: &TraversalState,
    layer_index: usize,
    natural_sizes: NaturalSizes,
) -> Option<BackgroundLayer> {
    let painting_area = painter.painting_area(fragment_builder, builder, layer_index);
    let positioning_area = painter.positioning_area(fragment_builder, builder, layer_index);
    let common =
        painter.common_properties(fragment_builder, builder, state, layer_index, painting_area);

    // https://drafts.csswg.org/css-backgrounds/#background-size
    enum ContainOrCover {
        Contain,
        Cover,
    }
    let size_contain_or_cover = |background_size| {
        let mut tile_size = positioning_area.size();
        if let Some(natural_ratio) = natural_sizes.ratio {
            let positioning_ratio = positioning_area.size().width / positioning_area.size().height;
            // Whether the tile width (as opposed to height)
            // is scaled to that of the positioning area
            let fit_width = match background_size {
                ContainOrCover::Contain => positioning_ratio <= natural_ratio,
                ContainOrCover::Cover => positioning_ratio > natural_ratio,
            };
            // The other dimension needs to be adjusted
            if fit_width {
                tile_size.height = tile_size.width / natural_ratio
            } else {
                tile_size.width = tile_size.height * natural_ratio
            }
        }
        tile_size
    };

    let b = painter.style.get_background();
    let svg = painter.style.get_svg();
    let (sizes, repeats, positions_x, positions_y) = if painter.mask {
        (
            &svg.mask_size.0[..],
            &svg.mask_repeat.0[..],
            &svg.mask_position_x.0[..],
            &svg.mask_position_y.0[..],
        )
    } else {
        (
            &b.background_size.0[..],
            &b.background_repeat.0[..],
            &b.background_position_x.0[..],
            &b.background_position_y.0[..],
        )
    };
    let mut tile_size = match get_cyclic(sizes, layer_index) {
        Size::Contain => size_contain_or_cover(ContainOrCover::Contain),
        Size::Cover => size_contain_or_cover(ContainOrCover::Cover),
        Size::ExplicitSize { width, height } => {
            let mut width = width.non_auto().map(|lp| {
                lp.0.to_used_value(Au::from_f32_px(positioning_area.size().width))
            });
            let mut height = height.non_auto().map(|lp| {
                lp.0.to_used_value(Au::from_f32_px(positioning_area.size().height))
            });

            if width.is_none() && height.is_none() {
                // Both computed values are 'auto':
                // use natural sizes, treating missing width or height as 'auto'
                width = natural_sizes.width;
                height = natural_sizes.height;
            }

            match (width, height) {
                (Some(w), Some(h)) => units::LayoutSize::new(w.to_f32_px(), h.to_f32_px()),
                (Some(w), None) => {
                    let h = if let Some(natural_ratio) = natural_sizes.ratio {
                        w.scale_by(1.0 / natural_ratio)
                    } else if let Some(natural_height) = natural_sizes.height {
                        natural_height
                    } else {
                        // Treated as 100%
                        Au::from_f32_px(positioning_area.size().height)
                    };
                    units::LayoutSize::new(w.to_f32_px(), h.to_f32_px())
                },
                (None, Some(h)) => {
                    let w = if let Some(natural_ratio) = natural_sizes.ratio {
                        h.scale_by(natural_ratio)
                    } else if let Some(natural_width) = natural_sizes.width {
                        natural_width
                    } else {
                        // Treated as 100%
                        Au::from_f32_px(positioning_area.size().width)
                    };
                    units::LayoutSize::new(w.to_f32_px(), h.to_f32_px())
                },
                // Both comptued values were 'auto', and neither natural size is present
                (None, None) => size_contain_or_cover(ContainOrCover::Contain),
            }
        },
    };

    if tile_size.width == 0.0 || tile_size.height == 0.0 {
        return None;
    }

    let RepeatXY(repeat_x, repeat_y) = *get_cyclic(repeats, layer_index);
    let result_x = layout_1d(
        &mut tile_size.width,
        repeat_x,
        get_cyclic(positions_x, layer_index),
        painting_area.min.x - positioning_area.min.x,
        painting_area.size().width,
        positioning_area.size().width,
    );
    let result_y = layout_1d(
        &mut tile_size.height,
        repeat_y,
        get_cyclic(positions_y, layer_index),
        painting_area.min.y - positioning_area.min.y,
        painting_area.size().height,
        positioning_area.size().height,
    );
    let bounds = units::LayoutRect::from_origin_and_size(
        positioning_area.min + Vector2D::new(result_x.bounds_origin, result_y.bounds_origin),
        Size2D::new(result_x.bounds_size, result_y.bounds_size),
    );
    let tile_spacing = units::LayoutSize::new(result_x.tile_spacing, result_y.tile_spacing);

    let blend_mode = *get_cyclic(&b.background_blend_mode.0, layer_index);
    Some(BackgroundLayer {
        common,
        bounds,
        tile_size,
        tile_spacing,
        repeat: result_x.repeat || result_y.repeat,
        blend_mode,
    })
}

/// Abstract over the horizontal or vertical dimension
/// Coordinates (0, 0) for the purpose of this function are the positioning area’s origin.
fn layout_1d(
    tile_size: &mut f32,
    mut repeat: Repeat,
    position: &LengthPercentage,
    painting_area_origin: f32,
    painting_area_size: f32,
    positioning_area_size: f32,
) -> Layout1DResult {
    // https://drafts.csswg.org/css-backgrounds/#background-repeat
    // > If background-repeat is round for one (or both) dimensions, there is a second step.
    // > The UA must scale the image in that dimension (or both dimensions) so that it fits
    // > a whole number of times in the background positioning area. In the case of the
    // > width (height is analogous):
    // >
    // > | If X ≠ 0 is the width of the image after step one and W is the width of the
    // > | background positioning area, then the rounded width X' = W / round(W / X) where
    // > | round() is a function that returns the nearest natural number (integer greater than
    // > | zero).
    if let Repeat::Round = repeat {
        let round = |number: f32| number.round().max(1.0);
        if positioning_area_size != 0.0 {
            *tile_size = positioning_area_size / round(positioning_area_size / *tile_size);
        }
    }
    // https://drafts.csswg.org/css-backgrounds/#background-position
    let mut position = position
        .to_used_value(Au::from_f32_px(positioning_area_size - *tile_size))
        .to_f32_px();
    let mut tile_spacing = 0.0;
    // https://drafts.csswg.org/css-backgrounds/#background-repeat
    if let Repeat::Space = repeat {
        // The most entire tiles we can fit
        let tile_count = (positioning_area_size / *tile_size).floor();
        if tile_count >= 2.0 {
            position = 0.0;
            // Make the outsides of the first and last of that many tiles
            // touch the edges of the positioning area:
            let total_space = positioning_area_size - *tile_size * tile_count;
            let spaces_count = tile_count - 1.0;
            tile_spacing = total_space / spaces_count;
        } else {
            repeat = Repeat::NoRepeat
        }
    }
    match repeat {
        Repeat::Repeat | Repeat::Round | Repeat::Space => {
            // WebRender’s `RepeatingImageDisplayItem` contains a `bounds` rectangle and:
            //
            // * The tiling is clipped to the intersection of `clip_rect` and `bounds`
            // * The origin (top-left corner) of `bounds` is the position
            //   of the “first” (top-left-most) tile.
            //
            // In the general case that first tile is not the one that is positioned by
            // `background-position`.
            // We want it to be the top-left-most tile that intersects with `clip_rect`.
            // We find it by offsetting by a whole number of strides,
            // then compute `bounds` such that:
            //
            // * Its bottom-right is the bottom-right of `clip_rect`
            // * Its top-left is the top-left of first tile.
            let tile_stride = *tile_size + tile_spacing;
            let offset = position - painting_area_origin;
            let bounds_origin = position - tile_stride * (offset / tile_stride).ceil();
            let bounds_end = painting_area_origin + painting_area_size;
            let bounds_size = bounds_end - bounds_origin;
            Layout1DResult {
                repeat: true,
                bounds_origin,
                bounds_size,
                tile_spacing,
            }
        },
        Repeat::NoRepeat => {
            // `RepeatingImageDisplayItem` always repeats in both dimension.
            // When we want only one of the dimensions to repeat,
            // we use the `bounds` rectangle to clip the tiling to one tile
            // in that dimension.
            Layout1DResult {
                repeat: false,
                bounds_origin: position,
                bounds_size: *tile_size,
                tile_spacing: 0.0,
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: wr::ColorF = wr::ColorF {
        r: 1.0,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    };
    const HALF_BLUE: wr::ColorF = wr::ColorF {
        r: 0.0,
        g: 0.0,
        b: 1.0,
        a: 0.5,
    };

    fn clip(layers: Vec<TextBackgroundLayer>) -> TextBackgroundClip {
        TextBackgroundClip {
            bounds: units::LayoutRect::new(
                units::LayoutPoint::new(10.0, 20.0),
                units::LayoutSize::new(100.0, 50.0),
            ),
            layers,
        }
    }

    #[test]
    fn background_clip_cycles_over_the_layers() {
        let clips = [Clip::BorderBox, Clip::Text];
        assert!(!is_text_clip(&clips, 0));
        assert!(is_text_clip(&clips, 1));
        // The list repeats over the background layers, the way every `background` list does.
        assert!(!is_text_clip(&clips, 2));
        assert!(is_text_clip(&clips, 3));
        // A box with no `background-clip` at all must not be treated as one, nor panic.
        assert!(!is_text_clip(&[], 0));
    }

    #[test]
    fn a_solid_text_background_shows_through_transparent_text() {
        let clip = clip(vec![TextBackgroundLayer::Solid(RED)]);
        let glyph = units::LayoutPoint::new(30.0, 40.0);
        // `color: transparent` leaves the background alone.
        assert_eq!(clip.color_at(glyph, wr::ColorF::TRANSPARENT), RED);
        // An opaque fill covers it, exactly as text over a normal background does.
        assert_eq!(clip.color_at(glyph, RED), RED);
        // A translucent fill lets it through, blended.
        assert_eq!(
            clip.color_at(glyph, HALF_BLUE),
            wr::ColorF::new(0.5, 0.0, 0.5, 1.0)
        );
    }

    /// The background is positioned relative to the box which owns it, so a glyph at the left edge
    /// of that box samples the start of the gradient no matter where the box is.
    #[test]
    fn a_text_background_samples_the_gradient_at_the_glyph() {
        let clip = clip(vec![TextBackgroundLayer::Gradient(
            gradient::SampledGradient::Linear {
                start: units::LayoutPoint::new(0.0, 0.0),
                end: units::LayoutPoint::new(100.0, 0.0),
                stops: vec![
                    wr::GradientStop {
                        offset: 0.0,
                        color: wr::ColorF::BLACK,
                    },
                    wr::GradientStop {
                        offset: 1.0,
                        color: wr::ColorF::WHITE,
                    },
                ]
                .into(),
                repeating: false,
            },
        )]);
        assert_eq!(
            clip.color_at(units::LayoutPoint::new(10.0, 45.0), wr::ColorF::TRANSPARENT),
            wr::ColorF::BLACK
        );
        assert_eq!(
            clip.color_at(units::LayoutPoint::new(60.0, 45.0), wr::ColorF::TRANSPARENT),
            wr::ColorF::new(0.5, 0.5, 0.5, 1.0)
        );
        assert_eq!(
            clip.color_at(
                units::LayoutPoint::new(110.0, 45.0),
                wr::ColorF::TRANSPARENT
            ),
            wr::ColorF::WHITE
        );
    }

    /// Layers are stored bottom-up, so the last one is what the text is drawn over.
    #[test]
    fn text_background_layers_paint_over_each_other() {
        let clip = clip(vec![
            TextBackgroundLayer::Solid(RED),
            TextBackgroundLayer::Solid(HALF_BLUE),
        ]);
        let glyph = units::LayoutPoint::new(30.0, 40.0);
        assert_eq!(
            clip.color_at(glyph, wr::ColorF::TRANSPARENT),
            wr::ColorF::new(0.5, 0.0, 0.5, 1.0)
        );
        assert_eq!(
            clip.color_at(glyph, wr::ColorF::new(0.0, 1.0, 0.0, 0.25)),
            wr::ColorF::new(0.375, 0.25, 0.375, 1.0)
        );
    }

    #[test]
    fn compositing_is_source_over() {
        assert_eq!(
            composite(HALF_BLUE, RED),
            wr::ColorF::new(0.5, 0.0, 0.5, 1.0)
        );
        assert_eq!(composite(wr::ColorF::TRANSPARENT, RED), RED);
        assert_eq!(composite(RED, wr::ColorF::TRANSPARENT), RED);
        // Two fully transparent layers have no color to divide by.
        assert_eq!(
            composite(wr::ColorF::TRANSPARENT, wr::ColorF::TRANSPARENT),
            wr::ColorF::TRANSPARENT
        );
    }
}
