/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::rc::Rc;

use app_units::Au;
use euclid::Size2D;
use style::Zero;
use style::color::mix::{ColorInterpolationMethod, ColorMixItem, HueInterpolationMethod, mix_many};
use style::color::{AbsoluteColor, ColorSpace};
use style::properties::ComputedValues;
use style::values::computed::image::{EndingShape, Gradient, LineDirection};
use style::values::computed::{Angle, AngleOrPercentage, Color, LengthPercentage, Position};
use style::values::generics::color::ColorMixFlags;
use style::values::generics::image::{
    Circle, ColorStop, Ellipse, GradientFlags, GradientItem, ShapeExtent,
};
use webrender_api::units::LayoutPixel;
use webrender_api::{
    self as wr, ConicGradient as WebRenderConicGradient, ExtendMode,
    Gradient as WebRenderLinearGradient, RadialGradient as WebRenderRadialGradient, units,
};

pub(super) enum WebRenderGradient {
    Linear(WebRenderLinearGradient),
    Radial(WebRenderRadialGradient),
    Conic(WebRenderConicGradient),
}

pub(super) fn build(
    style: &ComputedValues,
    gradient: &Gradient,
    size: Size2D<f32, LayoutPixel>,
    builder: &mut super::DisplayListBuilder,
) -> WebRenderGradient {
    match gradient {
        Gradient::Linear {
            items,
            direction,
            color_interpolation_method,
            flags,
            compat_mode: _,
        } => build_linear(
            style,
            items,
            direction,
            color_interpolation_method,
            *flags,
            size,
            builder,
        ),
        Gradient::Radial {
            shape,
            position,
            color_interpolation_method,
            items,
            flags,
            compat_mode: _,
        } => build_radial(
            style,
            items,
            shape,
            position,
            color_interpolation_method,
            *flags,
            size,
            builder,
        ),
        Gradient::Conic {
            angle,
            position,
            color_interpolation_method,
            items,
            flags,
        } => build_conic(
            style,
            *angle,
            position,
            color_interpolation_method,
            items,
            *flags,
            size,
            builder,
        ),
    }
}

/// The gradient line of a `linear-gradient()`: a unit vector along it and its length.
///
/// <https://drafts.csswg.org/css-images-3/#linear-gradients>
fn linear_line(
    line_direction: &LineDirection,
    gradient_box: Size2D<f32, LayoutPixel>,
) -> (units::LayoutVector2D, f32) {
    use style::values::specified::position::HorizontalPositionKeyword::*;
    use style::values::specified::position::VerticalPositionKeyword::*;
    use units::LayoutVector2D as Vec2;

    // A vector of length 1.0 in the direction of the gradient line
    let direction = match line_direction {
        LineDirection::Horizontal(Right) => Vec2::new(1., 0.),
        LineDirection::Vertical(Top) => Vec2::new(0., -1.),
        LineDirection::Horizontal(Left) => Vec2::new(-1., 0.),
        LineDirection::Vertical(Bottom) => Vec2::new(0., 1.),

        LineDirection::Angle(angle) => {
            let radians = angle.radians();
            // “`0deg` points upward,
            //  and positive angles represent clockwise rotation,
            //  so `90deg` point toward the right.”
            Vec2::new(radians.sin(), -radians.cos())
        },

        LineDirection::Corner(horizontal, vertical) => {
            // “If the argument instead specifies a corner of the box such as `to top left`,
            //  the gradient line must be angled such that it points
            //  into the same quadrant as the specified corner,
            //  and is perpendicular to a line intersecting
            //  the two neighboring corners of the gradient box.”

            // Note that that last line is a diagonal of the gradient box rectangle,
            // since two neighboring corners of a third corner
            // are necessarily opposite to each other.

            // `{ x: gradient_box.width, y: gradient_box.height }` is such a diagonal vector,
            // from the bottom left corner to the top right corner of the gradient box.
            // (Both coordinates are positive.)
            // Changing either or both signs produces the other three (oriented) diagonals.

            // Swapping the coordinates `{ x: gradient_box.height, y: gradient_box.height }`
            // produces a vector perpendicular to some diagonal of the rectangle.
            // Finally, we choose the sign of each cartesian coordinate
            // such that our vector points to the desired quadrant.

            let x = match horizontal {
                Right => gradient_box.height,
                Left => -gradient_box.height,
            };
            let y = match vertical {
                Top => -gradient_box.width,
                Bottom => gradient_box.width,
            };

            // `{ x, y }` is now a vector of arbitrary length
            // with the same direction as the gradient line.
            // This normalizes the length to 1.0:
            Vec2::new(x, y).normalize()
        },
    };

    // This formula is given as `abs(W * sin(A)) + abs(H * cos(A))` in a note in the spec, under
    // https://drafts.csswg.org/css-images-3/#linear-gradient-syntax
    //
    // Sketch of a proof:
    //
    // * Take the top side of the gradient box rectangle. It is a segment of length `W`
    // * Project onto the gradient line. You get a segment of length `abs(W * sin(A))`
    // * Similarly, the left side of the rectangle (length `H`)
    //   projects to a segment of length `abs(H * cos(A))`
    // * These two segments add up to exactly the gradient line.
    //
    // See the illustration in the example under
    // https://drafts.csswg.org/css-images-3/#linear-gradient-syntax
    let gradient_line_length =
        (gradient_box.width * direction.x).abs() + (gradient_box.height * direction.y).abs();

    (direction, gradient_line_length)
}

/// <https://drafts.csswg.org/css-images-3/#linear-gradients>
pub(super) fn build_linear(
    style: &ComputedValues,
    items: &[GradientItem<Color, LengthPercentage>],
    line_direction: &LineDirection,
    color_interpolation_method: &ColorInterpolationMethod,
    flags: GradientFlags,
    gradient_box: Size2D<f32, LayoutPixel>,
    builder: &mut super::DisplayListBuilder,
) -> WebRenderGradient {
    let (direction, gradient_line_length) = linear_line(line_direction, gradient_box);

    let half_gradient_line = direction * (gradient_line_length / 2.);
    let center = (gradient_box / 2.).to_vector().to_point();
    let start_point = center - half_gradient_line;
    let end_point = center + half_gradient_line;

    let extend_mode = gradient_extend_mode(flags);

    let mut color_stops =
        gradient_items_to_color_stops(style, items, Au::from_f32_px(gradient_line_length));
    let stops = create_webrender_stops(&mut color_stops, color_interpolation_method, extend_mode);

    WebRenderGradient::Linear(builder.wr().create_gradient(
        start_point,
        end_point,
        stops,
        extend_mode,
    ))
}

/// The resolved ending shape of a `radial-gradient()`: its center and radii within the
/// gradient box.
///
/// <https://drafts.csswg.org/css-images-3/#radial-gradients>
fn ending_shape(
    shape: &EndingShape,
    center: &Position,
    gradient_box: Size2D<f32, LayoutPixel>,
) -> (units::LayoutPoint, units::LayoutSize) {
    let center = units::LayoutPoint::new(
        center
            .horizontal
            .to_used_value(Au::from_f32_px(gradient_box.width))
            .to_f32_px(),
        center
            .vertical
            .to_used_value(Au::from_f32_px(gradient_box.height))
            .to_f32_px(),
    );
    let radii = match shape {
        EndingShape::Circle(circle) => {
            let radius = match circle {
                Circle::Radius(r) => r.0.px(),
                Circle::Extent(extent) => match extent {
                    ShapeExtent::ClosestSide | ShapeExtent::Contain => {
                        let vec = abs_vector_to_corner(gradient_box, center, f32::min);
                        vec.x.min(vec.y)
                    },
                    ShapeExtent::FarthestSide => {
                        let vec = abs_vector_to_corner(gradient_box, center, f32::max);
                        vec.x.max(vec.y)
                    },
                    ShapeExtent::ClosestCorner => {
                        abs_vector_to_corner(gradient_box, center, f32::min).length()
                    },
                    ShapeExtent::FarthestCorner | ShapeExtent::Cover => {
                        abs_vector_to_corner(gradient_box, center, f32::max).length()
                    },
                },
            };
            units::LayoutSize::new(radius, radius)
        },
        EndingShape::Ellipse(Ellipse::Radii(rx, ry)) => units::LayoutSize::new(
            rx.0.to_used_value(Au::from_f32_px(gradient_box.width))
                .to_f32_px(),
            ry.0.to_used_value(Au::from_f32_px(gradient_box.height))
                .to_f32_px(),
        ),
        EndingShape::Ellipse(Ellipse::Extent(extent)) => match extent {
            ShapeExtent::ClosestSide | ShapeExtent::Contain => {
                abs_vector_to_corner(gradient_box, center, f32::min).to_size()
            },
            ShapeExtent::FarthestSide => {
                abs_vector_to_corner(gradient_box, center, f32::max).to_size()
            },
            ShapeExtent::ClosestCorner => {
                abs_vector_to_corner(gradient_box, center, f32::min).to_size()
                    * (std::f32::consts::FRAC_1_SQRT_2 * 2.0)
            },
            ShapeExtent::FarthestCorner | ShapeExtent::Cover => {
                abs_vector_to_corner(gradient_box, center, f32::max).to_size()
                    * (std::f32::consts::FRAC_1_SQRT_2 * 2.0)
            },
        },
    };
    (center, radii)
}

/// Returns the distance to the nearest or farthest sides in the respective dimension,
/// depending on `select`.
fn abs_vector_to_corner(
    gradient_box: units::LayoutSize,
    center: units::LayoutPoint,
    select: impl Fn(f32, f32) -> f32,
) -> units::LayoutVector2D {
    let left = center.x.abs();
    let top = center.y.abs();
    let right = (gradient_box.width - center.x).abs();
    let bottom = (gradient_box.height - center.y).abs();
    units::LayoutVector2D::new(select(left, right), select(top, bottom))
}

/// <https://drafts.csswg.org/css-images-3/#radial-gradients>
#[expect(clippy::too_many_arguments)]
pub(super) fn build_radial(
    style: &ComputedValues,
    items: &[GradientItem<Color, LengthPercentage>],
    shape: &EndingShape,
    center: &Position,
    color_interpolation_method: &ColorInterpolationMethod,
    flags: GradientFlags,
    gradient_box: Size2D<f32, LayoutPixel>,
    builder: &mut super::DisplayListBuilder,
) -> WebRenderGradient {
    let (center, radii) = ending_shape(shape, center, gradient_box);

    // “The gradient line’s starting point is at the center of the gradient,
    //  and it extends toward the right, with the ending point on the point
    //  where the gradient line intersects the ending shape.”
    let gradient_line_length = radii.width;

    let extend_mode = gradient_extend_mode(flags);

    let mut color_stops =
        gradient_items_to_color_stops(style, items, Au::from_f32_px(gradient_line_length));
    let stops = create_webrender_stops(&mut color_stops, color_interpolation_method, extend_mode);

    WebRenderGradient::Radial(builder.wr().create_radial_gradient(
        center,
        radii,
        stops,
        extend_mode,
    ))
}

/// <https://drafts.csswg.org/css-images-4/#conic-gradients>
#[expect(clippy::too_many_arguments)]
fn build_conic(
    style: &ComputedValues,
    angle: Angle,
    center: &Position,
    color_interpolation_method: &ColorInterpolationMethod,
    items: &[GradientItem<Color, AngleOrPercentage>],
    flags: GradientFlags,
    gradient_box: Size2D<f32, LayoutPixel>,
    builder: &mut super::DisplayListBuilder<'_>,
) -> WebRenderGradient {
    let center = units::LayoutPoint::new(
        center
            .horizontal
            .to_used_value(Au::from_f32_px(gradient_box.width))
            .to_f32_px(),
        center
            .vertical
            .to_used_value(Au::from_f32_px(gradient_box.height))
            .to_f32_px(),
    );

    let extend_mode = gradient_extend_mode(flags);

    let mut color_stops = conic_gradient_items_to_color_stops(style, items);
    let stops = create_webrender_stops(&mut color_stops, color_interpolation_method, extend_mode);

    WebRenderGradient::Conic(builder.wr().create_conic_gradient(
        center,
        angle.radians(),
        stops,
        extend_mode,
    ))
}

fn conic_gradient_items_to_color_stops(
    style: &ComputedValues,
    items: &[GradientItem<Color, AngleOrPercentage>],
) -> Vec<ColorStop<AbsoluteColor, f32>> {
    // Remove color transititon hints, which are not supported yet.
    // https://drafts.csswg.org/css-images-4/#color-transition-hint
    //
    // This gives an approximation of the gradient that might be visibly wrong,
    // but maybe better than not parsing that value at all?
    // It’s debatble whether that’s better or worse
    // than not parsing and allowing authors to set a fallback.
    // Either way, the best outcome is to add support.
    // Gecko does so by approximating the non-linear interpolation
    // by up to 10 piece-wise linear segments (9 intermediate color stops)
    items
        .iter()
        .filter_map(|item| {
            match item {
                GradientItem::SimpleColorStop(color) => Some(ColorStop {
                    color: style.resolve_color(color),
                    position: None,
                }),
                GradientItem::ComplexColorStop { color, position } => Some(ColorStop {
                    color: style.resolve_color(color),
                    position: match position {
                        AngleOrPercentage::Percentage(percentage) => Some(percentage.0),
                        AngleOrPercentage::Angle(angle) => Some(angle.degrees() / 360.),
                    },
                }),
                // FIXME: approximate like in:
                // https://searchfox.org/mozilla-central/rev/f98dad153b59a985efd4505912588d4651033395/layout/painting/nsCSSRenderingGradients.cpp#315-391
                GradientItem::InterpolationHint(_) => None,
            }
        })
        .collect()
}

fn gradient_items_to_color_stops(
    style: &ComputedValues,
    items: &[GradientItem<Color, LengthPercentage>],
    gradient_line_length: Au,
) -> Vec<ColorStop<AbsoluteColor, f32>> {
    // Remove color transititon hints, which are not supported yet.
    // https://drafts.csswg.org/css-images-4/#color-transition-hint
    //
    // This gives an approximation of the gradient that might be visibly wrong,
    // but maybe better than not parsing that value at all?
    // It’s debatble whether that’s better or worse
    // than not parsing and allowing authors to set a fallback.
    // Either way, the best outcome is to add support.
    // Gecko does so by approximating the non-linear interpolation
    // by up to 10 piece-wise linear segments (9 intermediate color stops)
    items
        .iter()
        .filter_map(|item| {
            match item {
                GradientItem::SimpleColorStop(color) => Some(ColorStop {
                    color: style.resolve_color(color),
                    position: None,
                }),
                GradientItem::ComplexColorStop { color, position } => Some(ColorStop {
                    color: style.resolve_color(color),
                    position: Some(if gradient_line_length.is_zero() {
                        0.
                    } else {
                        position.to_used_value(gradient_line_length).to_f32_px()
                            / gradient_line_length.to_f32_px()
                    }),
                }),
                // FIXME: approximate like in:
                // https://searchfox.org/mozilla-central/rev/f98dad153b59a985efd4505912588d4651033395/layout/painting/nsCSSRenderingGradients.cpp#315-391
                GradientItem::InterpolationHint(_) => None,
            }
        })
        .collect()
}

fn create_webrender_stops(
    stops: &mut [ColorStop<AbsoluteColor, f32>],
    interpolation_method: &ColorInterpolationMethod,
    extend_mode: ExtendMode,
) -> Vec<wr::GradientStop> {
    let stops = fixup_stops(stops);
    if interpolation_method.space != ColorSpace::Srgb {
        return interpolate_gradient_stop_colors(&stops, interpolation_method, extend_mode);
    }

    stops
        .iter()
        .map(|stop| wr::GradientStop {
            color: super::rgba(stop.color),
            offset: stop.position,
        })
        .collect()
}

#[derive(Clone, Copy)]
struct UsedColorStop {
    color: AbsoluteColor,
    position: f32,
}

/// <https://drafts.csswg.org/css-images-4/#color-stop-fixup>
fn fixup_stops(stops: &mut [ColorStop<AbsoluteColor, f32>]) -> Vec<UsedColorStop> {
    assert!(!stops.is_empty());

    // https://drafts.csswg.org/css-images-4/#color-stop-fixup
    if let first_position @ None = &mut stops.first_mut().unwrap().position {
        *first_position = Some(0.);
    }
    if let last_position @ None = &mut stops.last_mut().unwrap().position {
        *last_position = Some(1.);
    }

    let mut iter = stops.iter_mut();
    let mut max_so_far = iter.next().unwrap().position.unwrap();
    for stop in iter {
        if let Some(position) = &mut stop.position {
            if *position < max_so_far {
                *position = max_so_far
            } else {
                max_so_far = *position
            }
        }
    }

    let mut used_color_stops = Vec::with_capacity(stops.len());
    let mut iter = stops.iter().enumerate();
    let (_, first) = iter.next().unwrap();
    let first_stop_position = first.position.unwrap();
    used_color_stops.push(UsedColorStop {
        position: first_stop_position,
        color: first.color,
    });
    if stops.len() == 1 {
        used_color_stops.push(used_color_stops[0]);
    }

    let mut last_positioned_stop_index = 0;
    let mut last_positioned_stop_position = first_stop_position;
    for (i, stop) in iter {
        if let Some(position) = stop.position {
            let step_count = i - last_positioned_stop_index;
            if step_count > 1 {
                let step = (position - last_positioned_stop_position) / step_count as f32;
                for j in 1..step_count {
                    let color = stops[last_positioned_stop_index + j].color;
                    let position = last_positioned_stop_position + j as f32 * step;
                    used_color_stops.push(UsedColorStop { position, color })
                }
            }
            last_positioned_stop_index = i;
            last_positioned_stop_position = position;
            used_color_stops.push(UsedColorStop {
                position,
                color: stop.color,
            })
        }
    }

    used_color_stops
}

/// This is a port of Gecko's WrColorStopInterpolator:
///
/// See
/// <https://searchfox.org/firefox-main/rev/4b851f6b592ecf1112ee47dd25e8de28c892ad67/layout/painting/nsCSSRenderingGradients.cpp#1200>
fn interpolate_gradient_stop_colors(
    stops: &[UsedColorStop],
    interpolation_method: &ColorInterpolationMethod,
    extend_mode: wr::ExtendMode,
) -> Vec<wr::GradientStop> {
    // This could be made tunable, but at 1.0/128 the error is largely
    // irrelevant, as WebRender re-encodes it to 128 pairs of stops.
    //
    // Note that we don't attempt to place the positions of these stops
    // precisely at intervals, we just add this many extra stops across the
    // range where it is convenient.
    const FULL_RANGE_EXTRA_STOPS: usize = 128;

    // This indicates that we want to extend the end position on the last stop,
    // which only matters if this is a CSS non-repeating gradient with
    // StyleHueInterpolationMethod::Longer (only valid for hsl/hwb/lch/oklch).
    //
    // For the specific case of longer hue interpolation on a CSS non-repeating
    // gradient, we have to pretend there is another stop at position=1.0 that
    // duplicates the last stop, this is probably only used for things like a
    // color wheel.  No such problem for SVG as it doesn't have that complexity.
    let extend = extend_mode == wr::ExtendMode::Clamp
        && interpolation_method.hue == HueInterpolationMethod::Longer;

    // We always emit at least two stops (start and end) for each input stop,
    // which avoids ambiguity with incomplete oklch/lch/hsv/hsb color stops for
    // the last stop pair, where the last color stop can't be interpreted on its
    // own because it actually depends on the previous stop.
    let mut output = Vec::with_capacity(stops.len() * 2 + FULL_RANGE_EXTRA_STOPS);

    // This loop intentionally iterates extra stops at the beginning and end
    // if extending was requested, or in the degenerate case where only one
    // color stop was specified.
    let extend = extend || stops.len() == 1;
    let mut iter_stops = stops.len() - 1;
    if extend {
        iter_stops += 2;
    }

    for index in 0..iter_stops {
        let this_index = if extend {
            index.saturating_sub(1)
        } else {
            index
        };

        let next_index = if extend && (index == iter_stops - 1 || index == 0) {
            this_index
        } else {
            this_index + 1
        };

        let start = &stops[this_index];
        let end = &stops[next_index];
        let mut start_position = start.position;
        let mut end_position = end.position;

        // For CSS non-repeating gradients with longer hue specified, we have to
        // pretend there is a stop beyond the last stop, and one before the first.
        // This is never the case on SVG gradients as they only use shorter hue.
        //
        // See https://bugzilla.mozilla.org/show_bug.cgi?id=1885716 for more info.
        let mut extra_stops = 0;
        if extend {
            // If we're extending, we just need a single new stop, which will
            // duplicate the end being extended; do not create interpolated stops
            // within the extension area!
            if index == 0 {
                start_position = start_position.min(0.0);
                extra_stops = 1;
            }
            if index == iter_stops - 1 {
                end_position = end_position.max(1.0);
                extra_stops = 1;
            }
        }

        if extra_stops == 0 {
            // Within the actual gradient range, figure out how many extra stops
            // to use for this section of the gradient.
            extra_stops = (end_position * FULL_RANGE_EXTRA_STOPS as f32).floor() as u32;
            extra_stops = extra_stops.clamp(1, FULL_RANGE_EXTRA_STOPS as u32);
        }

        let step = 1.0 / (extra_stops as f32);
        for extra_stop in 0..=extra_stops {
            let progress = (extra_stop as f32) * step;
            let position = start_position + progress * (end_position - start_position);

            let start_color = start.color;
            let end_color = end.color;
            let color = mix_many(
                *interpolation_method,
                [
                    ColorMixItem::new(start_color, 1.0 - progress),
                    ColorMixItem::new(end_color, progress),
                ],
                ColorMixFlags::empty(),
            );

            output.push(wr::GradientStop {
                color: super::rgba(color),
                offset: position,
            });
        }
    }

    output
}

/// `background-clip: text` samples the background at each glyph position instead of handing it to
/// WebRender, because WebRender cannot clip a primitive to a glyph run. The gradient is therefore
/// resolved here into concrete color stops, and evaluated at a point.
///
/// One approximation versus a real clip: the gradient is sampled once per glyph, at its origin,
/// so a single glyph of a large font shows one color rather than a stretch of the gradient.
#[derive(Clone, Debug)]
pub(crate) enum SampledGradient {
    Linear {
        start: units::LayoutPoint,
        end: units::LayoutPoint,
        stops: Rc<[wr::GradientStop]>,
        repeating: bool,
    },
    Radial {
        center: units::LayoutPoint,
        radii: units::LayoutSize,
        stops: Rc<[wr::GradientStop]>,
        repeating: bool,
    },
}

impl SampledGradient {
    /// The color of this gradient at `point`, which is in the same coordinate space as the
    /// gradient box it was resolved against.
    pub(crate) fn sample(&self, point: units::LayoutPoint) -> wr::ColorF {
        match self {
            SampledGradient::Linear {
                start,
                end,
                stops,
                repeating,
            } => {
                let line = *end - *start;
                let length_squared = line.square_length();
                // How far along the gradient line `point` is, as a fraction of its length.
                let position = if length_squared > 0.0 {
                    (point - *start).dot(line) / length_squared
                } else {
                    0.
                };
                sample_stops(stops, position, *repeating)
            },
            SampledGradient::Radial {
                center,
                radii,
                stops,
                repeating,
            } => {
                let offset = point - *center;
                // The same point of the ending shape, expressed as a fraction of its radius.
                let position = if radii.width > 0. && radii.height > 0. {
                    let x = offset.x / radii.width;
                    let y = offset.y / radii.height;
                    (x * x + y * y).sqrt()
                } else {
                    0.
                };
                sample_stops(stops, position, *repeating)
            },
        }
    }
}

/// Resolve the stops of `gradient`, sized to a `size` box, so that it can be sampled per glyph.
/// `None` for `conic-gradient()`, which has no sampling support yet: such a background layer
/// simply is not painted, rather than painting a box that `background-clip: text` forbids.
pub(crate) fn sample_for_text(
    style: &ComputedValues,
    gradient: &Gradient,
    size: units::LayoutSize,
) -> Option<SampledGradient> {
    match gradient {
        Gradient::Linear {
            items,
            direction,
            color_interpolation_method,
            flags,
            compat_mode: _,
        } => {
            let (direction, gradient_line_length) = linear_line(direction, size);
            let half_gradient_line = direction * (gradient_line_length / 2.);
            let center = (size / 2.).to_vector().to_point();
            let extend_mode = gradient_extend_mode(*flags);
            let mut color_stops =
                gradient_items_to_color_stops(style, items, Au::from_f32_px(gradient_line_length));
            Some(SampledGradient::Linear {
                start: center - half_gradient_line,
                end: center + half_gradient_line,
                stops: create_webrender_stops(
                    &mut color_stops,
                    color_interpolation_method,
                    extend_mode,
                )
                .into(),
                repeating: extend_mode == wr::ExtendMode::Repeat,
            })
        },
        Gradient::Radial {
            shape,
            position,
            color_interpolation_method,
            items,
            flags,
            compat_mode: _,
        } => {
            let (center, radii) = ending_shape(shape, position, size);
            let extend_mode = gradient_extend_mode(*flags);
            let mut color_stops =
                gradient_items_to_color_stops(style, items, Au::from_f32_px(radii.width));
            Some(SampledGradient::Radial {
                center,
                radii,
                stops: create_webrender_stops(
                    &mut color_stops,
                    color_interpolation_method,
                    extend_mode,
                )
                .into(),
                repeating: extend_mode == wr::ExtendMode::Repeat,
            })
        },
        Gradient::Conic { .. } => None,
    }
}

fn gradient_extend_mode(flags: GradientFlags) -> ExtendMode {
    if flags.contains(GradientFlags::REPEATING) {
        wr::ExtendMode::Repeat
    } else {
        wr::ExtendMode::Clamp
    }
}

/// The color of a gradient whose stops are `stops` at `position` along it, interpolating in
/// premultiplied alpha like the spec requires for the colors of a gradient
/// (<https://drafts.csswg.org/css-images-4/#gradients>).
fn sample_stops(stops: &[wr::GradientStop], mut position: f32, repeating: bool) -> wr::ColorF {
    let (Some(first), Some(last)) = (stops.first(), stops.last()) else {
        return wr::ColorF::TRANSPARENT;
    };
    if repeating {
        // A repeating gradient tiles the stop range along its axis, in both directions.
        position -= position.floor();
    } else if position <= first.offset {
        // Outside of a non-repeating gradient, the end colors are padded infinitely.
        return first.color;
    } else if position >= last.offset {
        return last.color;
    }
    // The stops are sorted by offset, so this is the last stop at or before `position`. There is
    // always one, and always one after it, because of the checks above.
    let upper = stops.partition_point(|stop| stop.offset <= position);
    let before = &stops[upper - 1];
    let after = &stops[upper];
    let span = after.offset - before.offset;
    let progress = if span > 0. {
        (position - before.offset) / span
    } else {
        0.
    };
    mix_colors(before.color, after.color, progress)
}

fn mix_colors(from: wr::ColorF, to: wr::ColorF, progress: f32) -> wr::ColorF {
    let premultiplied =
        |color: wr::ColorF| [color.r * color.a, color.g * color.a, color.b * color.a];
    let alpha = from.a + (to.a - from.a) * progress;
    if alpha <= 0. {
        return wr::ColorF::TRANSPARENT;
    }
    let from_rgb = premultiplied(from);
    let to_rgb = premultiplied(to);
    let channel = |index: usize| {
        let from = from_rgb[index];
        ((from + (to_rgb[index] - from) * progress) / alpha).clamp(0., 1.)
    };
    wr::ColorF {
        r: channel(0),
        g: channel(1),
        b: channel(2),
        a: alpha,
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
    const BLUE: wr::ColorF = wr::ColorF {
        r: 0.0,
        g: 0.0,
        b: 1.0,
        a: 1.0,
    };

    fn stops(stops: &[(f32, wr::ColorF)]) -> Rc<[wr::GradientStop]> {
        stops
            .iter()
            .map(|(offset, color)| wr::GradientStop {
                offset: *offset,
                color: *color,
            })
            .collect()
    }

    fn gradient(v: Vec<(f32, wr::ColorF)>) -> SampledGradient {
        SampledGradient::Linear {
            start: units::LayoutPoint::new(0., 0.),
            end: units::LayoutPoint::new(100., 0.),
            stops: stops(&v),
            repeating: false,
        }
    }

    /// <https://drafts.csswg.org/css-images-4/#gradients>
    #[test]
    fn a_non_repeating_gradient_pads_its_end_colors() {
        let stops = stops(&[(0.25, RED), (0.75, BLUE)]);
        assert_eq!(sample_stops(&stops, 0.0, false), RED);
        assert_eq!(sample_stops(&stops, 1.0, false), BLUE);
    }

    #[test]
    fn stops_interpolate_linearly_between_their_offsets() {
        let stops = stops(&[(0., RED), (1., BLUE)]);
        assert_eq!(sample_stops(&stops, 0., false), RED);
        assert_eq!(
            sample_stops(&stops, 0.5, false),
            wr::ColorF::new(0.5, 0.0, 0.5, 1.0)
        );
        assert_eq!(
            sample_stops(&stops, 0.75, false),
            wr::ColorF::new(0.25, 0.0, 0.75, 1.0)
        );
    }

    #[test]
    fn a_repeating_gradient_tiles_in_both_directions() {
        let stops = stops(&[(0., RED), (1., BLUE)]);
        assert_eq!(
            sample_stops(&stops, 1.25, true),
            sample_stops(&stops, 0.25, false)
        );
        assert_eq!(
            sample_stops(&stops, -0.25, true),
            sample_stops(&stops, 0.75, false)
        );
    }

    #[test]
    fn a_gradient_without_stops_paints_nothing() {
        assert_eq!(sample_stops(&[], 0.5, false), wr::ColorF::TRANSPARENT);
    }

    /// Interpolating in straight alpha darkens the middle of a fade to transparency, which is why
    /// both the spec and WebRender premultiply first.
    #[test]
    fn colors_mix_in_premultiplied_alpha() {
        let color = mix_colors(wr::ColorF::TRANSPARENT, wr::ColorF::WHITE, 0.5);
        assert_eq!(color.a, 0.5);
        assert_eq!(
            (color.r, color.g, color.b),
            (1.0, 1.0, 1.0),
            "got {color:?}"
        );
    }

    #[test]
    fn a_linear_gradient_ignores_the_perpendicular_axis() {
        let gradient = gradient(vec![(0., wr::ColorF::BLACK), (1., wr::ColorF::WHITE)]);
        assert_eq!(
            gradient.sample(units::LayoutPoint::new(25., 40.)),
            wr::ColorF::new(0.25, 0.25, 0.25, 1.0)
        );
        assert_eq!(
            gradient.sample(units::LayoutPoint::new(50., -7.)),
            wr::ColorF::new(0.5, 0.5, 0.5, 1.0)
        );
        assert_eq!(
            gradient.sample(units::LayoutPoint::new(-10., 0.)),
            wr::ColorF::BLACK
        );
    }

    #[test]
    fn a_gradient_line_of_zero_length_shows_its_first_color() {
        let gradient = SampledGradient::Linear {
            start: units::LayoutPoint::new(5., 5.),
            end: units::LayoutPoint::new(5., 5.),
            stops: stops(&[(0., RED), (1., BLUE)]),
            repeating: false,
        };
        assert_eq!(gradient.sample(units::LayoutPoint::new(80., 3.)), RED);
    }

    #[test]
    fn a_radial_gradient_follows_its_ending_shape() {
        let gradient = SampledGradient::Radial {
            center: units::LayoutPoint::new(50., 50.),
            radii: units::LayoutSize::new(50., 25.),
            stops: stops(&[(0., wr::ColorF::BLACK), (1., wr::ColorF::WHITE)]),
            repeating: false,
        };
        assert_eq!(
            gradient.sample(units::LayoutPoint::new(50., 50.)),
            wr::ColorF::BLACK
        );
        // Half of either radius is halfway along the gradient, whichever axis it is measured on.
        let halfway = wr::ColorF::new(0.5, 0.5, 0.5, 1.0);
        assert_eq!(gradient.sample(units::LayoutPoint::new(75., 50.)), halfway);
        assert_eq!(gradient.sample(units::LayoutPoint::new(50., 62.5)), halfway);
        assert_eq!(
            gradient.sample(units::LayoutPoint::new(200., 50.)),
            wr::ColorF::WHITE
        );
    }

    #[test]
    fn an_empty_ending_shape_shows_its_first_color() {
        let gradient = SampledGradient::Radial {
            center: units::LayoutPoint::new(50., 50.),
            radii: units::LayoutSize::new(0., 0.),
            stops: stops(&[(0., RED), (1., BLUE)]),
            repeating: false,
        };
        assert_eq!(gradient.sample(units::LayoutPoint::new(50., 50.)), RED);
        assert_eq!(gradient.sample(units::LayoutPoint::new(10., 90.)), RED);
    }
}
