/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::default::Default;
use std::f64::consts::{FRAC_PI_2, PI};
use std::str::FromStr;

use euclid::Angle;
use euclid::approxeq::ApproxEq;
use euclid::default::{Point2D, Rect, Size2D, Transform2D};
use fonts_traits::{FontDataAndIndex, FontIdentifier};
use kurbo::{
    BezPath, Circle, Ellipse, ParamCurve as _, ParamCurveArclen as _, ParamCurveNearest as _,
    PathEl, Point, Rect as KurboRect, RoundedRect, RoundedRectRadii, Shape, Triangle,
};
use malloc_size_of::MallocSizeOf;
use malloc_size_of_derive::MallocSizeOf;
use pixels::SharedSnapshot;
use serde::{Deserialize, Serialize};
use servo_base::Epoch;
use servo_base::generic_channel::GenericSender;
pub use servo_base::generic_channel::SAFE_MAX_IPC_FDS;
use strum::{Display, EnumString};
use style::color::AbsoluteColor;
use webrender_api::ImageKey;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Path(pub BezPath);

impl MallocSizeOf for Path {
    fn size_of(&self, _ops: &mut malloc_size_of::MallocSizeOfOps) -> usize {
        std::mem::size_of_val(self.0.elements())
    }
}

pub struct IndexSizeError;

#[derive(Clone, Copy, Debug)]
pub struct RoundRectRadius {
    pub x: f64,
    pub y: f64,
}

pub enum RangeError {
    /// `radii` was not a list of size one, two, three, or four.
    InvalidSize,
    /// A radius was negative.
    NegativeRadius,
}

impl Path {
    pub fn new() -> Self {
        Self(BezPath::new())
    }

    pub fn from_svg(s: &str) -> Self {
        Self::from_svg_with_arc_tolerance(s, SVG_PATH_ARC_TOLERANCE)
    }

    pub fn from_svg_with_arc_tolerance(s: &str, arc_tolerance: f64) -> Self {
        if !s.as_bytes().iter().any(|&b| b == b'a' || b == b'A') {
            return Self(BezPath::from_svg(s).unwrap_or_default());
        }
        Self(svg_path_parser::parse_with_arc_tolerance(s, arc_tolerance).unwrap_or_default())
    }

    /// Approximate an SVG ellipse with four 90-degree cubic-Bezier arcs matching `usvg`.
    pub fn from_svg_ellipse_quadrants_with_tolerance(
        cx: f64,
        cy: f64,
        rx: f64,
        ry: f64,
        arc_tolerance: f64,
    ) -> Self {
        if !rx.is_finite()
            || !ry.is_finite()
            || rx <= 0.0
            || ry <= 0.0
            || !cx.is_finite()
            || !cy.is_finite()
        {
            return Self::new();
        }
        let mut path = BezPath::new();
        let mut prev = Point::new(cx + rx, cy);
        path.move_to(prev);
        let radii = kurbo::Vec2::new(rx, ry);
        for to in [
            Point::new(cx, cy + ry),
            Point::new(cx - rx, cy),
            Point::new(cx, cy - ry),
            Point::new(cx + rx, cy),
        ] {
            let svg_arc = kurbo::SvgArc {
                from: prev,
                to,
                radii,
                x_rotation: 0.0,
                large_arc: false,
                sweep: true,
            };
            match kurbo::Arc::from_svg_arc(&svg_arc) {
                Some(arc) => {
                    arc.to_cubic_beziers(arc_tolerance, |p1, p2, p| {
                        path.curve_to(p1, p2, p);
                    });
                },
                None => path.line_to(to),
            }
            prev = to;
        }
        path.close_path();
        Self(path)
    }

    pub fn from_svg_circle(cx: f64, cy: f64, r: f64) -> Self {
        if r.is_finite() && r > 0.0 && cx.is_finite() && cy.is_finite() {
            Self(Circle::new((cx, cy), r).to_path(SVG_PATH_ARC_TOLERANCE))
        } else {
            Self::new()
        }
    }

    pub fn from_svg_ellipse(cx: f64, cy: f64, rx: f64, ry: f64) -> Self {
        if rx.is_finite()
            && ry.is_finite()
            && rx > 0.0
            && ry > 0.0
            && cx.is_finite()
            && cy.is_finite()
        {
            Self(Ellipse::new((cx, cy), (rx, ry), 0.0).to_path(SVG_PATH_ARC_TOLERANCE))
        } else {
            Self::new()
        }
    }

    pub fn from_svg_rect(x: f64, y: f64, w: f64, h: f64, rx: f64, ry: f64) -> Self {
        if !(x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite())
            || w <= 0.0
            || h <= 0.0
        {
            return Self::new();
        }
        let rx = if rx.is_finite() && rx > 0.0 {
            rx.min(w * 0.5)
        } else {
            0.0
        };
        let ry = if ry.is_finite() && ry > 0.0 {
            ry.min(h * 0.5)
        } else {
            0.0
        };
        if rx <= 0.0 && ry <= 0.0 {
            return Self(KurboRect::new(x, y, x + w, y + h).to_path(0.1));
        }
        if (rx - ry).abs() <= 1e-6 {
            return Self(
                RoundedRect::new(x, y, x + w, y + h, RoundedRectRadii::from_single_radius(rx))
                    .to_path(0.1),
            );
        }
        const KAPPA: f64 = 0.5522847498307936;
        let kx = rx * KAPPA;
        let ky = ry * KAPPA;
        let mut p = BezPath::new();
        p.move_to((x + rx, y));
        p.line_to((x + w - rx, y));
        p.curve_to((x + w - rx + kx, y), (x + w, y + ry - ky), (x + w, y + ry));
        p.line_to((x + w, y + h - ry));
        p.curve_to(
            (x + w, y + h - ry + ky),
            (x + w - rx + kx, y + h),
            (x + w - rx, y + h),
        );
        p.line_to((x + rx, y + h));
        p.curve_to((x + rx - kx, y + h), (x, y + h - ry + ky), (x, y + h - ry));
        p.line_to((x, y + ry));
        p.curve_to((x, y + ry - ky), (x + rx - kx, y), (x + rx, y));
        p.close_path();
        Self(p)
    }

    pub fn total_length(&self) -> f64 {
        self.0.segments().map(|seg| seg.arclen(1e-3)).sum()
    }

    pub fn point_at_length(&self, distance: f64) -> (f64, f64) {
        let mut segments = self.0.segments();
        let Some(first_seg) = segments.next() else {
            for el in self.0.elements() {
                if let PathEl::MoveTo(pt) = el {
                    return (pt.x, pt.y);
                }
            }
            return (0.0, 0.0);
        };
        if !distance.is_finite() || distance <= 0.0 {
            let start = first_seg.start();
            return (start.x, start.y);
        }
        let mut acc = 0.0;
        let mut last_seg = first_seg;
        for seg in std::iter::once(first_seg).chain(segments) {
            last_seg = seg;
            let seg_len = seg.arclen(1e-3);
            if acc + seg_len >= distance {
                let t = if seg_len > 0.0 {
                    seg.inv_arclen((distance - acc).clamp(0.0, seg_len), 1e-3)
                } else {
                    0.0
                };
                let pt = seg.eval(t);
                return (pt.x, pt.y);
            }
            acc += seg_len;
        }
        let end = last_seg.end();
        (end.x, end.y)
    }

    pub fn transform(&mut self, transform: Transform2D<f64>) {
        self.0.apply_affine(transform.into());
    }

    /// <https://html.spec.whatwg.org/multipage/#ensure-there-is-a-subpath>
    pub fn ensure_there_is_a_subpath(&mut self, x: f64, y: f64) {
        // The user agent must check to see if the path has its need new subpath flag set.
        if self.0.elements().is_empty() {
            // If it does, then the user agent must create a new subpath with the point (x, y)
            // as its first (and only) point,
            // as if the moveTo() method had been called,
            // and must then unset the path's need new subpath flag.
            self.0.move_to((x, y));
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-closepath>
    pub fn close_path(&mut self) {
        // must do nothing if the object's path has no subpaths
        if matches!(self.0.elements().last(), None | Some(PathEl::ClosePath)) {
            return;
        }
        // Otherwise, it must mark the last subpath as closed,
        // create a new subpath whose first point is the same as the previous subpath's first point,
        // and finally add this new subpath to the path.
        self.0.close_path();
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-moveto>
    pub fn move_to(&mut self, x: f64, y: f64) {
        // Step 1. If either of the arguments are infinite or NaN, then return.
        if !(x.is_finite() && y.is_finite()) {
            return;
        }

        // Step 2. Create a new subpath with the specified point as its first (and only) point.
        self.0.move_to((x, y));
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-lineto>
    pub fn line_to(&mut self, x: f64, y: f64) {
        // Step 1. If either of the arguments are infinite or NaN, then return.
        if !(x.is_finite() && y.is_finite()) {
            return;
        }

        // Step 2. If the object's path has no subpaths, then ensure there is a subpath for (x, y).
        self.ensure_there_is_a_subpath(x, y);

        // Step 3. Otherwise, connect the last point in the subpath to the given point (x, y) using a straight line,
        // and then add the given point (x, y) to the subpath.
        self.0.line_to((x, y));
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-quadraticcurveto>
    pub fn quadratic_curve_to(&mut self, cpx: f64, cpy: f64, x: f64, y: f64) {
        // Step 1. If any of the arguments are infinite or NaN, then return.
        if !(cpx.is_finite() && cpy.is_finite() && x.is_finite() && y.is_finite()) {
            return;
        }

        // Step 2. Ensure there is a subpath for (cpx, cpy).
        self.ensure_there_is_a_subpath(cpx, cpy);

        // 3. Connect the last point in the subpath to the given point (x, y)
        // using a quadratic Bézier curve with control point (cpx, cpy). [BEZIER]
        // 4. Add the given point (x, y) to the subpath.
        self.0.quad_to((cpx, cpy), (x, y));
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-beziercurveto>
    pub fn bezier_curve_to(&mut self, cp1x: f64, cp1y: f64, cp2x: f64, cp2y: f64, x: f64, y: f64) {
        // Step 1. If any of the arguments are infinite or NaN, then return.
        if !(cp1x.is_finite() &&
            cp1y.is_finite() &&
            cp2x.is_finite() &&
            cp2y.is_finite() &&
            x.is_finite() &&
            y.is_finite())
        {
            return;
        }

        // Step 2. Ensure there is a subpath for (cp1x, cp1y).
        self.ensure_there_is_a_subpath(cp1x, cp1y);

        // Step 3. Connect the last point in the subpath to the given point (x, y)
        // using a cubic Bézier curve with control points (cp1x, cp1y) and (cp2x, cp2y). [BEZIER]
        // Step 4. Add the point (x, y) to the subpath.
        self.0.curve_to((cp1x, cp1y), (cp2x, cp2y), (x, y));
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-arcto>
    pub fn arc_to(
        &mut self,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        radius: f64,
    ) -> Result<(), IndexSizeError> {
        // Step 1. If any of the arguments are infinite or NaN, then return.
        if !(x1.is_finite() &&
            y1.is_finite() &&
            x2.is_finite() &&
            y2.is_finite() &&
            radius.is_finite())
        {
            return Ok(());
        }

        // Step 2. Ensure there is a subpath for (x1, y1).
        self.ensure_there_is_a_subpath(x1, y1);

        // Step 3. If either radius is negative, then throw an "IndexSizeError" DOMException.
        if radius < 0.0 {
            return Err(IndexSizeError);
        }

        // Step 4. Let the point (x0, y0) be the last point in the subpath.
        let Point { x: x0, y: y0 } = self.last_point().unwrap();

        // Step 5. If the point (x0, y0) is equal to the point (x1, y1),
        // or if the point (x1, y1) is equal to the point (x2, y2),
        // or if radius is zero, then add the point (x1, y1) to the subpath,
        // and connect that point to the previous point (x0, y0) by a straight line.
        if ((x0, y0) == (x1, y1)) || ((x1, y1) == (x2, y2)) || radius.approx_eq(&0.0) {
            self.0.line_to((x1, y1));
            return Ok(());
        }

        // Step 6. Otherwise, if the points (x0, y0), (x1, y1), and (x2, y2)
        // all lie on a single straight line, then add the point (x1, y1) to the subpath,
        // and connect that point to the previous point (x0, y0) by a straight line.
        let direction = Triangle::from_coords((x0, y0), (x1, y1), (x2, y2)).area();
        if direction.approx_eq(&0.0) {
            self.0.line_to((x1, y1));
            return Ok(());
        }

        // Step 7. Otherwise, let The Arc be the shortest arc given by circumference of the circle
        // that has radius radius, and that has one point tangent to the half-infinite line
        // that crosses the point (x0, y0) and ends at the point (x1, y1),
        // and that has a different point tangent to the half-infinite line that ends at the point (x1, y1)
        // and crosses the point (x2, y2).
        // The points at which this circle touches these two lines are called the start
        // and end tangent points respectively.
        // Connect the point (x0, y0) to the start tangent point by a straight line,
        // adding the start tangent point to the subpath,
        // and then connect the start tangent point to the end tangent point by The Arc,
        // adding the end tangent point to the subpath.

        let a2 = (x0 - x1).powi(2) + (y0 - y1).powi(2);
        let b2 = (x1 - x2).powi(2) + (y1 - y2).powi(2);
        let d = {
            let c2 = (x0 - x2).powi(2) + (y0 - y2).powi(2);
            let cosx = (a2 + b2 - c2) / (2.0 * (a2 * b2).sqrt());
            let sinx = (1.0 - cosx.powi(2)).sqrt();
            radius / ((1.0 - cosx) / sinx)
        };

        // first tangent point
        let anx = (x1 - x0) / a2.sqrt();
        let any = (y1 - y0) / a2.sqrt();
        let tp1 = Point2D::new(x1 - anx * d, y1 - any * d);

        // second tangent point
        let bnx = (x1 - x2) / b2.sqrt();
        let bny = (y1 - y2) / b2.sqrt();
        let tp2 = Point2D::new(x1 - bnx * d, y1 - bny * d);

        // arc center and angles
        let anticlockwise = direction < 0.0;
        let cx = tp1.x + any * radius * if anticlockwise { 1.0 } else { -1.0 };
        let cy = tp1.y - anx * radius * if anticlockwise { 1.0 } else { -1.0 };
        let angle_start = (tp1.y - cy).atan2(tp1.x - cx);
        let angle_end = (tp2.y - cy).atan2(tp2.x - cx);

        self.0.line_to((tp1.x, tp1.y));

        self.arc(cx, cy, radius, angle_start, angle_end, anticlockwise)
    }

    pub fn last_point(&mut self) -> Option<Point> {
        self.0.current_position()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-arc>
    pub fn arc(
        &mut self,
        x: f64,
        y: f64,
        radius: f64,
        start_angle: f64,
        end_angle: f64,
        counterclockwise: bool,
    ) -> Result<(), IndexSizeError> {
        // ellipse() with both radii are equal and rotation is 0.
        self.ellipse(
            x,
            y,
            radius,
            radius,
            0.,
            start_angle,
            end_angle,
            counterclockwise,
        )
    }

    #[expect(clippy::too_many_arguments)]
    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-ellipse>
    pub fn ellipse(
        &mut self,
        x: f64,
        y: f64,
        radius_x: f64,
        radius_y: f64,
        rotation_angle: f64,
        start_angle: f64,
        end_angle: f64,
        counterclockwise: bool,
    ) -> Result<(), IndexSizeError> {
        // Step 1. If any of the arguments are infinite or NaN, then return.
        if !(x.is_finite() &&
            y.is_finite() &&
            radius_x.is_finite() &&
            radius_y.is_finite() &&
            rotation_angle.is_finite() &&
            start_angle.is_finite() &&
            end_angle.is_finite())
        {
            return Ok(());
        }

        // Step 2. If either radiusX or radiusY are negative, then throw an "IndexSizeError" DOMException.
        if radius_x < 0.0 || radius_y < 0.0 {
            return Err(IndexSizeError);
        }

        let mut start = Angle::radians(start_angle);
        let mut end = Angle::radians(end_angle);

        // Wrap angles mod 2 * PI if necessary
        if !counterclockwise && start > end + Angle::two_pi() ||
            counterclockwise && end > start + Angle::two_pi()
        {
            start = start.positive();
            end = end.positive();
        }

        // Calculate the total arc we're going to sweep.
        let sweep = match counterclockwise {
            true => {
                if end - start == Angle::two_pi() {
                    -Angle::two_pi()
                } else if end > start {
                    -(Angle::two_pi() - (end - start))
                } else {
                    -(start - end)
                }
            },
            false => {
                if start - end == Angle::two_pi() {
                    Angle::two_pi()
                } else if start > end {
                    Angle::two_pi() - (start - end)
                } else {
                    end - start
                }
            },
        };

        self.append_ellipse_arc(
            (x, y),
            (radius_x, radius_y),
            start.radians,
            sweep.radians,
            rotation_angle,
        );

        Ok(())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-rect>
    pub fn rect(&mut self, x: f64, y: f64, w: f64, h: f64) {
        // Step 1. If any of the arguments are infinite or NaN, then return.
        if !(x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite()) {
            return;
        }

        // Step 2. Create a new subpath containing just the four points
        // (x, y), (x+w, y), (x+w, y+h), (x, y+h), in that order,
        // with those four points connected by straight lines.
        self.0.move_to((x, y));
        self.0.line_to((x + w, y));
        self.0.line_to((x + w, y + h));
        self.0.line_to((x, y + h));

        // Step 3. Mark the subpath as closed.
        self.0.close_path();

        // Step 4. Create a new subpath with the point (x, y) as the only point in the subpath.
        self.0.move_to((x, y));
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-roundrect>
    pub fn round_rect(
        &mut self,
        mut x: f64,
        mut y: f64,
        mut w: f64,
        mut h: f64,
        radii: &[RoundRectRadius],
    ) -> Result<(), RangeError> {
        // Step 1. If any of x, y, w, or h are infinite or NaN, then return.
        if !(x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite()) {
            return Ok(());
        }

        // Step 3. If radii is not a list of size one, two, three, or four, then throw a
        // RangeError.
        if radii.is_empty() || radii.len() > 4 {
            return Err(RangeError::InvalidSize);
        }

        // Steps 4 - 5. If any radius is infinite or NaN, then return; if any radius is negative,
        // then throw a RangeError.
        for radius in radii {
            if !(radius.x.is_finite() && radius.y.is_finite()) {
                return Ok(());
            }
            if radius.x < 0.0 || radius.y < 0.0 {
                return Err(RangeError::NegativeRadius);
            }
        }
        // From now on, radii is called normalizedRadii in spec.
        let normalized_radii = radii;
        // Steps 6 - 10. Assign upperLeft, upperRight, lowerRight and lowerLeft.
        let (mut upper_left, mut upper_right, mut lower_right, mut lower_left) =
            match normalized_radii {
                // If normalizedRadii's size is 1, then set upperLeft, upperRight, lowerRight,
                // and lowerLeft to normalizedRadii[0].
                [a] => (*a, *a, *a, *a),
                // If normalizedRadii's size is 2, then set upperLeft and lowerRight to
                // normalizedRadii[0] and set upperRight and lowerLeft to normalizedRadii[1].
                [a, b] => (*a, *b, *a, *b),
                // If normalizedRadii's size is 3, then set upperLeft to normalizedRadii[0],
                // set upperRight and lowerLeft to normalizedRadii[1],
                // and set lowerRight to normalizedRadii[2].
                [a, b, c] => (*a, *b, *c, *b),
                // If normalizedRadii's size is 4, then set upperLeft to normalizedRadii[0],
                // set upperRight to normalizedRadii[1], set lowerRight to normalizedRadii[2],
                // and set lowerLeft to normalizedRadii[3].
                [a, b, c, d] => (*a, *b, *c, *d),
                _ => unreachable!(),
            };

        // Not explicitly stated in steps. See non-normative part of `roundRect` in
        // <https://html.spec.whatwg.org/multipage/#building-paths>
        // When w is negative, the rounded rectangle is flipped horizontally, which means that
        // the radius values that normally apply to the left corners are used on the right and
        // vice versa. Similarly, when h is negative, the rounded rect is flipped vertically.
        let (orig_x, orig_y) = (x, y);
        let counterclockwise = (w < 0.0) != (h < 0.0);
        use std::mem::swap;
        if w < 0.0 {
            swap(&mut upper_left, &mut upper_right);
            swap(&mut lower_left, &mut lower_right);
            x += w;
            w = -w;
        }
        if h < 0.0 {
            swap(&mut upper_left, &mut lower_left);
            swap(&mut upper_right, &mut lower_right);
            y += h;
            h = -h;
        }

        // Step 11. Corner curves must not overlap. Scale all radii to prevent this.
        let top = upper_left.x + upper_right.x;
        let right = upper_right.y + lower_right.y;
        let bottom = lower_right.x + lower_left.x;
        let left = upper_left.y + lower_left.y;
        let scale = (w / top).min(h / right).min(w / bottom).min(h / left);
        if scale < 1.0 {
            upper_left.x *= scale;
            upper_left.y *= scale;
            upper_right.x *= scale;
            upper_right.y *= scale;
            lower_right.x *= scale;
            lower_right.y *= scale;
            lower_left.x *= scale;
            lower_left.y *= scale;
        }

        // Step 12. Create a new subpath.
        let mut subpath = Path::new();
        // Step 12.1. Move to the point (x + upperLeft["x"], y).
        subpath.0.move_to((x + upper_left.x, y));
        // Step 12.2. Draw a straight line to the point (x + w − upperRight["x"], y).
        subpath.0.line_to((x + w - upper_right.x, y));
        // Step 12.3. Draw an arc to the point (x + w, y + upperRight["y"]).
        subpath.round_rect_arc(
            x + w - upper_right.x,
            y + upper_right.y,
            upper_right.x,
            upper_right.y,
            -FRAC_PI_2,
        );
        // Step 12.4. Draw a straight line to the point (x + w, y + h − lowerRight["y"]).
        subpath.0.line_to((x + w, y + h - lower_right.y));
        // Step 12.5. Draw an arc to the point (x + w − lowerRight["x"], y + h).
        subpath.round_rect_arc(
            x + w - lower_right.x,
            y + h - lower_right.y,
            lower_right.x,
            lower_right.y,
            0.0,
        );
        // Step 12.6. Draw a straight line to the point (x + lowerLeft["x"], y + h).
        subpath.0.line_to((x + lower_left.x, y + h));
        // Step 12.7. Draw an arc to the point (x, y + h − lowerLeft["y"]).
        subpath.round_rect_arc(
            x + lower_left.x,
            y + h - lower_left.y,
            lower_left.x,
            lower_left.y,
            FRAC_PI_2,
        );
        // Step 12.8. Draw a straight line to the point (x, y + upperLeft["y"]).
        subpath.0.line_to((x, y + upper_left.y));
        // Step 12.9. Draw an arc to the point (x + upperLeft["x"], y).
        subpath.round_rect_arc(
            x + upper_left.x,
            y + upper_left.y,
            upper_left.x,
            upper_left.y,
            PI,
        );

        // Step 13. Mark the subpath as closed.
        subpath.0.close_path();

        if counterclockwise {
            subpath.0 = subpath.0.reverse_subpaths();
        }
        self.0.extend(subpath.0.elements().iter().cloned());

        // Step 14. Create a new subpath with the original point (x, y) as the only point in the
        // subpath.
        self.0.move_to((orig_x, orig_y));

        Ok(())
    }

    fn append_ellipse_arc(
        &mut self,
        center: (f64, f64),
        radii: (f64, f64),
        start_angle: f64,
        sweep: f64,
        rotation: f64,
    ) {
        let arc = kurbo::Arc::new(center, radii, start_angle, sweep, rotation);
        let mut iter = arc.path_elements(0.01);

        let Some(PathEl::MoveTo(start_point)) = iter.next() else {
            unreachable!()
        };
        self.line_to(start_point.x, start_point.y);
        if sweep.abs() > 1e-3 {
            self.0.extend(iter);
        }
    }

    /// Appends a quarter arc, sweeping clockwise by [`FRAC_PI_2`], for a `roundRect` corner.
    #[inline]
    fn round_rect_arc(&mut self, cx: f64, cy: f64, rx: f64, ry: f64, start_angle: f64) {
        self.append_ellipse_arc((cx, cy), (rx, ry), start_angle, FRAC_PI_2, 0.0);
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-ispointinpath>
    pub fn is_point_in_path(&self, x: f64, y: f64, fill_rule: FillRule) -> bool {
        let p = Point::new(x, y);
        // Step 1. If x or y are infinite or NaN, then return false.
        if !p.is_finite() {
            return false;
        }

        // Step 2. If the point given by the x and y coordinates,
        // when treated as coordinates in the canvas coordinate space unaffected by the current transformation,
        // is inside the intended path for path as determined by the fill rule indicated by fillRule,
        // then return true.
        // Open subpaths must be implicitly closed when computing the area inside the path,
        // without affecting the actual subpaths.
        let mut path = self.clone();
        path.close_path();
        let winding = path.0.winding(p);
        let is_inside = match fill_rule {
            FillRule::Nonzero => winding != 0,
            FillRule::Evenodd => (winding % 2) != 0,
        };
        if is_inside {
            return true;
        }
        // Points on the path itself must be considered to be inside the path.
        path.0
            .segments()
            .any(|seg| seg.nearest(p, 0.00001).distance_sq < 0.00001)
    }

    pub fn bounding_box(&self) -> Rect<f64> {
        if self.0.segments().next().is_none() {
            return self.0.control_box().into();
        }
        self.0.bounding_box().into()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, MallocSizeOf)]
pub enum FillRule {
    Nonzero,
    Evenodd,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, MallocSizeOf, PartialEq, Serialize)]
pub struct CanvasId(pub u64);

#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct CompositionOptions {
    pub alpha: f64,
    pub composition_operation: CompositionOrBlending,
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum CanvasFilterOp {
    Blur(f32),
    Brightness(f32),
    Contrast(f32),
    Grayscale(f32),
    HueRotate(f32),
    Invert(f32),
    Opacity(f32),
    Saturate(f32),
    Sepia(f32),
    DropShadow {
        offset_x: f32,
        offset_y: f32,
        blur: f32,
        color: AbsoluteColor,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct ShadowOptions {
    pub offset_x: f64,
    pub offset_y: f64,
    pub blur: f64,
    pub color: AbsoluteColor,
}

impl ShadowOptions {
    /// <https://html.spec.whatwg.org/multipage/#when-shadows-are-drawn>
    pub fn need_to_draw_shadow(&self) -> bool {
        // Shadows are only drawn if the opacity component of the alpha component of the shadow color is nonzero
        self.color.alpha != 0.0 &&
        // and either the shadowBlur is nonzero, or the shadowOffsetX is nonzero, or the shadowOffsetY is nonzero.
            (self.offset_x != 0.0 ||
                self.offset_y != 0.0 ||
                self.blur != 0.0)
    }
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct LineOptions {
    pub width: f64,
    pub cap_style: LineCapStyle,
    pub join_style: LineJoinStyle,
    pub miter_limit: f64,
    pub dash: Vec<f32>,
    pub dash_offset: f64,
}

pub type CanvasMsg = (CanvasId, CanvasCommand);

#[derive(Debug, Deserialize, Serialize, Display, MallocSizeOf)]
pub enum CanvasCommand {
    /// This is used for resizing (when size is provided) or just clearing the canvas (when size is `None`).
    Recreate(Option<Size2D<u64>>),
    /// Destroy the canvas (its id will be invalidated).
    Destroy,
    SetImageKey(ImageKey),
    DrawImage(
        SharedSnapshot,
        Rect<f64>,
        Rect<f64>,
        bool,
        ShadowOptions,
        CompositionOptions,
        Transform2D<f64>,
    ),
    DrawEmptyImage(
        Size2D<u32>,
        Rect<f64>,
        Rect<f64>,
        ShadowOptions,
        CompositionOptions,
        Transform2D<f64>,
    ),
    DrawImageInOther(
        CanvasId,
        Rect<f64>,
        Rect<f64>,
        bool,
        ShadowOptions,
        CompositionOptions,
        Transform2D<f64>,
    ),
    ClearRect(Rect<f32>, Transform2D<f64>),
    ClipPath(Path, FillRule, Transform2D<f64>),
    PopClips(usize),
    SetFilter(Vec<CanvasFilterOp>),
    FillPath(
        FillOrStrokeStyle,
        Path,
        FillRule,
        ShadowOptions,
        CompositionOptions,
        Transform2D<f64>,
    ),
    FillText(
        Rect<f64>,
        Vec<TextRun>,
        FillOrStrokeStyle,
        ShadowOptions,
        CompositionOptions,
        Transform2D<f64>,
    ),
    StrokeText(
        Rect<f64>,
        Vec<TextRun>,
        FillOrStrokeStyle,
        LineOptions,
        ShadowOptions,
        CompositionOptions,
        Transform2D<f64>,
    ),
    FillRect(
        Rect<f32>,
        FillOrStrokeStyle,
        ShadowOptions,
        CompositionOptions,
        Transform2D<f64>,
    ),
    GetImageData(Option<Rect<u32>>, GenericSender<SharedSnapshot>),
    PutImageData(Rect<u32>, SharedSnapshot),
    StrokeRect(
        Rect<f32>,
        FillOrStrokeStyle,
        LineOptions,
        ShadowOptions,
        CompositionOptions,
        Transform2D<f64>,
    ),
    StrokePath(
        Path,
        FillOrStrokeStyle,
        LineOptions,
        ShadowOptions,
        CompositionOptions,
        Transform2D<f64>,
    ),
    UpdateImage(Option<Epoch>),
    ProcessBatchMessages(Vec<CanvasCommand>),
}

impl CanvasCommand {
    /// Conservatively estimate the number of IPC file descriptors (shared-memory handles
    /// and IPC channel endpoints) required to serialize this command in multiprocess mode.
    pub fn estimated_ipc_fds(&self) -> usize {
        match self {
            Self::Recreate(_) |
            Self::Destroy |
            Self::SetImageKey(_) |
            Self::DrawEmptyImage(..) |
            Self::DrawImageInOther(..) |
            Self::ClearRect(..) |
            Self::ClipPath(..) |
            Self::PopClips(_) |
            Self::SetFilter(_) |
            Self::UpdateImage(_) => 0,
            // `SharedSnapshot` holds an `Arc<GenericSharedMemory>` (1 FD).
            Self::DrawImage(..) | Self::PutImageData(..) => 1,
            // `GenericSender<SharedSnapshot>` holds an `IpcSender` endpoint (1 FD).
            Self::GetImageData(..) => 1,
            Self::FillPath(style, ..) |
            Self::FillRect(_, style, ..) |
            Self::StrokeRect(_, style, ..) |
            Self::StrokePath(_, style, ..) => style.estimated_ipc_fds(),
            Self::FillText(_, text_runs, style, ..) |
            Self::StrokeText(_, text_runs, style, ..) => {
                let runs_fds: usize = text_runs
                    .iter()
                    .map(TextRun::estimated_ipc_fds)
                    .fold(0usize, usize::saturating_add);
                style.estimated_ipc_fds().saturating_add(runs_fds)
            },
            Self::ProcessBatchMessages(commands) => commands
                .iter()
                .map(CanvasCommand::estimated_ipc_fds)
                .fold(0usize, usize::saturating_add),
        }
    }

    /// Split oversized `FillText`, `StrokeText`, or `ProcessBatchMessages` commands into
    /// consecutive commands each fitting within `max_fds` estimated IPC file descriptors
    /// while preserving all drawing attributes and exact visual order.
    pub fn split_for_ipc_fd_budget(self, max_fds: usize) -> Vec<CanvasCommand> {
        if self.estimated_ipc_fds() <= max_fds {
            return vec![self];
        }
        match self {
            Self::FillText(
                bounds,
                text_runs,
                style,
                shadow_options,
                composition_options,
                transform,
            ) => {
                let chunks = split_text_runs_for_fd_budget(
                    text_runs,
                    style.estimated_ipc_fds(),
                    max_fds,
                );
                let chunk_count = chunks.len();
                let mut style = Some(style);
                chunks
                    .into_iter()
                    .enumerate()
                    .map(|(idx, runs)| {
                        let chunk_style = if idx + 1 == chunk_count {
                            style.take().unwrap()
                        } else {
                            style.as_ref().unwrap().clone()
                        };
                        Self::FillText(
                            bounds,
                            runs,
                            chunk_style,
                            shadow_options,
                            composition_options,
                            transform,
                        )
                    })
                    .collect()
            },
            Self::StrokeText(
                bounds,
                text_runs,
                style,
                line_options,
                shadow_options,
                composition_options,
                transform,
            ) => {
                let chunks = split_text_runs_for_fd_budget(
                    text_runs,
                    style.estimated_ipc_fds(),
                    max_fds,
                );
                let chunk_count = chunks.len();
                let mut style = Some(style);
                let mut line_options = Some(line_options);
                chunks
                    .into_iter()
                    .enumerate()
                    .map(|(idx, runs)| {
                        let (chunk_style, chunk_line_options) = if idx + 1 == chunk_count {
                            (style.take().unwrap(), line_options.take().unwrap())
                        } else {
                            (
                                style.as_ref().unwrap().clone(),
                                line_options.as_ref().unwrap().clone(),
                            )
                        };
                        Self::StrokeText(
                            bounds,
                            runs,
                            chunk_style,
                            chunk_line_options,
                            shadow_options,
                            composition_options,
                            transform,
                        )
                    })
                    .collect()
            },
            Self::ProcessBatchMessages(commands) => commands
                .into_iter()
                .flat_map(|cmd| cmd.split_for_ipc_fd_budget(max_fds))
                .collect(),
            other => vec![other],
        }
    }
}

fn split_text_runs_for_fd_budget(
    text_runs: Vec<TextRun>,
    style_fds: usize,
    max_fds: usize,
) -> Vec<Vec<TextRun>> {
    if text_runs.is_empty() {
        return vec![text_runs];
    }
    let mut chunks = Vec::new();
    let mut current = Vec::new();
    let mut current_fds = style_fds;

    for run in text_runs {
        let run_fds = run.estimated_ipc_fds();
        if !current.is_empty() && current_fds.saturating_add(run_fds) > max_fds {
            chunks.push(std::mem::take(&mut current));
            current_fds = style_fds;
        }
        current_fds = current_fds.saturating_add(run_fds);
        current.push(run);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct CanvasGradientStop {
    pub offset: f64,
    pub color: AbsoluteColor,
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct LinearGradientStyle {
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
    pub stops: Vec<CanvasGradientStop>,
}

impl LinearGradientStyle {
    pub fn new(
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
        stops: Vec<CanvasGradientStop>,
    ) -> LinearGradientStyle {
        LinearGradientStyle {
            x0,
            y0,
            x1,
            y1,
            stops,
        }
    }
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct RadialGradientStyle {
    pub x0: f64,
    pub y0: f64,
    pub r0: f64,
    pub x1: f64,
    pub y1: f64,
    pub r1: f64,
    pub stops: Vec<CanvasGradientStop>,
}

impl RadialGradientStyle {
    pub fn new(
        x0: f64,
        y0: f64,
        r0: f64,
        x1: f64,
        y1: f64,
        r1: f64,
        stops: Vec<CanvasGradientStop>,
    ) -> RadialGradientStyle {
        RadialGradientStyle {
            x0,
            y0,
            r0,
            x1,
            y1,
            r1,
            stops,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, MallocSizeOf)]
pub struct SurfaceStyle {
    pub surface_data: SharedSnapshot,
    pub surface_size: Size2D<u32>,
    pub repeat_x: bool,
    pub repeat_y: bool,
    pub transform: Transform2D<f32>,
}

impl SurfaceStyle {
    pub fn new(
        surface_data: SharedSnapshot,
        surface_size: Size2D<u32>,
        repeat_x: bool,
        repeat_y: bool,
        transform: Transform2D<f32>,
    ) -> Self {
        Self {
            surface_data,
            surface_size,
            repeat_x,
            repeat_y,
            transform,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, MallocSizeOf)]
pub enum FillOrStrokeStyle {
    Color(AbsoluteColor),
    LinearGradient(LinearGradientStyle),
    RadialGradient(RadialGradientStyle),
    Surface(SurfaceStyle),
}

impl FillOrStrokeStyle {
    pub fn estimated_ipc_fds(&self) -> usize {
        match self {
            Self::Color(_) | Self::LinearGradient(_) | Self::RadialGradient(_) => 0,
            // `SurfaceStyle` carries a `SharedSnapshot` (`GenericSharedMemory` -> 1 FD).
            Self::Surface(_) => 1,
        }
    }

    pub fn is_zero_size_gradient(&self) -> bool {
        match self {
            Self::RadialGradient(pattern) => {
                let centers_equal = (pattern.x0, pattern.y0) == (pattern.x1, pattern.y1);
                let radii_equal = pattern.r0 == pattern.r1;
                (centers_equal && radii_equal) || pattern.stops.is_empty()
            },
            Self::LinearGradient(pattern) => {
                (pattern.x0, pattern.y0) == (pattern.x1, pattern.y1) || pattern.stops.is_empty()
            },
            Self::Color(..) | Self::Surface(..) => false,
        }
    }

    pub fn x_bound(&self) -> Option<u32> {
        match self {
            Self::Surface(pattern) => {
                if pattern.repeat_x {
                    None
                } else {
                    Some(pattern.surface_size.width)
                }
            },
            Self::Color(..) | Self::LinearGradient(..) | Self::RadialGradient(..) => None,
        }
    }

    pub fn y_bound(&self) -> Option<u32> {
        match self {
            Self::Surface(pattern) => {
                if pattern.repeat_y {
                    None
                } else {
                    Some(pattern.surface_size.height)
                }
            },
            Self::Color(..) | Self::LinearGradient(..) | Self::RadialGradient(..) => None,
        }
    }
}

#[derive(
    Clone, Copy, Debug, Display, Deserialize, EnumString, MallocSizeOf, PartialEq, Serialize,
)]
pub enum LineCapStyle {
    Butt = 0,
    Round = 1,
    Square = 2,
}

#[derive(
    Clone, Copy, Debug, Deserialize, Display, EnumString, MallocSizeOf, PartialEq, Serialize,
)]
pub enum LineJoinStyle {
    Round = 0,
    Bevel = 1,
    Miter = 2,
}

#[derive(Clone, Copy, Debug, Deserialize, Display, EnumString, PartialEq, Serialize)]
#[strum(serialize_all = "kebab-case")]
pub enum RepetitionStyle {
    Repeat,
    RepeatX,
    RepeatY,
    NoRepeat,
}

/// <https://drafts.csswg.org/compositing/#compositemode>
#[derive(
    Clone, Copy, Debug, Deserialize, Display, EnumString, MallocSizeOf, PartialEq, Serialize,
)]
#[strum(serialize_all = "kebab-case")]
pub enum CompositionStyle {
    Clear,
    Copy,
    SourceOver,
    DestinationOver,
    SourceIn,
    DestinationIn,
    SourceOut,
    DestinationOut,
    SourceAtop,
    DestinationAtop,
    Xor,
    Lighter,
    // PlusDarker,
    // PlusLighter,
}

/// <https://drafts.csswg.org/compositing/#ltblendmodegt>
#[derive(
    Clone, Copy, Debug, Deserialize, Display, EnumString, MallocSizeOf, PartialEq, Serialize,
)]
#[strum(serialize_all = "kebab-case")]
pub enum BlendingStyle {
    // Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
    Hue,
    Saturation,
    Color,
    Luminosity,
}

#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum CompositionOrBlending {
    Composition(CompositionStyle),
    Blending(BlendingStyle),
}

impl Default for CompositionOrBlending {
    fn default() -> CompositionOrBlending {
        CompositionOrBlending::Composition(CompositionStyle::SourceOver)
    }
}

impl FromStr for CompositionOrBlending {
    type Err = ();

    fn from_str(string: &str) -> Result<CompositionOrBlending, ()> {
        if let Ok(op) = CompositionStyle::from_str(string) {
            return Ok(CompositionOrBlending::Composition(op));
        }

        if let Ok(op) = BlendingStyle::from_str(string) {
            return Ok(CompositionOrBlending::Blending(op));
        }

        Err(())
    }
}

#[derive(Debug, Deserialize, Serialize, MallocSizeOf)]
pub struct GlyphAndPosition {
    pub id: u32,
    pub point: Point2D<f32>,
}

#[derive(Deserialize, Serialize, MallocSizeOf)]
pub struct CanvasFont {
    /// A [`FontIdentifier`] for this [`CanvasFont`], maybe either `Local` or `Web`.
    pub identifier: FontIdentifier,
    /// If this font is a web font, this field contains the data for the font. If
    /// the font is a local font, it will be `None`.
    pub data: Option<FontDataAndIndex>,
}

impl CanvasFont {
    pub fn estimated_ipc_fds(&self) -> usize {
        usize::from(self.data.is_some())
    }

    pub fn font_data_and_index(&self) -> Option<FontDataAndIndex> {
        match &self.identifier {
            FontIdentifier::Local(local_font_identifier) => {
                local_font_identifier.font_data_and_index()
            },
            FontIdentifier::Web(_) => self.data.clone(),
            FontIdentifier::ArrayBuffer(_) => self.data.clone(),
        }
    }
}

#[derive(Deserialize, Serialize, MallocSizeOf)]
pub struct TextRun {
    pub font: CanvasFont,
    pub pt_size: f32,
    pub glyphs_and_positions: Vec<GlyphAndPosition>,
    pub advance: f32,
    pub bounds: Rect<f64>,
}

impl TextRun {
    pub fn estimated_ipc_fds(&self) -> usize {
        self.font.estimated_ipc_fds()
    }
}

impl std::fmt::Debug for TextRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextRun")
            .field("glyphs_and_positions", &self.glyphs_and_positions)
            .field("size", &self.bounds)
            .finish()
    }
}

const SVG_PATH_ARC_TOLERANCE: f64 = 1e-3;

mod svg_path_parser {
    use kurbo::{Arc, BezPath, Point, SvgArc, SvgParseError};

    struct Lexer<'a> {
        data: &'a str,
        ix: usize,
        last_pt: Point,
    }

    impl<'a> Lexer<'a> {
        fn new(data: &'a str) -> Self {
            Self {
                data,
                ix: 0,
                last_pt: Point::ORIGIN,
            }
        }

        fn skip_ws(&mut self) {
            while let Some(&c) = self.data.as_bytes().get(self.ix) {
                if !(c == b' ' || c == 9 || c == 10 || c == 12 || c == 13) {
                    break;
                }
                self.ix += 1;
            }
        }

        fn get_byte(&mut self) -> Option<u8> {
            self.data.as_bytes().get(self.ix).map(|&c| {
                self.ix += 1;
                c
            })
        }

        fn unget(&mut self) {
            self.ix -= 1;
        }

        fn get_cmd(&mut self, last_cmd: u8) -> Option<u8> {
            self.skip_ws();
            if let Some(c) = self.get_byte() {
                if c.is_ascii_alphabetic() {
                    return Some(c);
                } else if last_cmd != 0
                    && (c == b'-' || c == b'+' || c == b'.' || c.is_ascii_digit())
                {
                    self.unget();
                    return Some(last_cmd);
                } else {
                    self.unget();
                }
            }
            None
        }

        fn opt_comma(&mut self) {
            self.skip_ws();
            if let Some(c) = self.get_byte() {
                if c != b',' {
                    self.unget();
                }
            }
        }

        fn get_number(&mut self) -> Result<f64, SvgParseError> {
            self.skip_ws();
            let start = self.ix;
            let c = self.get_byte().ok_or(SvgParseError::UnexpectedEof)?;
            if !(c == b'-' || c == b'+') {
                self.unget();
            }
            let mut digit_count = 0;
            let mut seen_period = false;
            while let Some(c) = self.get_byte() {
                if c.is_ascii_digit() {
                    digit_count += 1;
                } else if c == b'.' && !seen_period {
                    seen_period = true;
                } else {
                    self.unget();
                    break;
                }
            }
            if let Some(c) = self.get_byte() {
                if c == b'e' || c == b'E' {
                    let mut c = self.get_byte().ok_or(SvgParseError::Wrong)?;
                    if c == b'-' || c == b'+' {
                        c = self.get_byte().ok_or(SvgParseError::Wrong)?;
                    }
                    if !c.is_ascii_digit() {
                        return Err(SvgParseError::Wrong);
                    }
                    while let Some(c) = self.get_byte() {
                        if !c.is_ascii_digit() {
                            self.unget();
                            break;
                        }
                    }
                } else {
                    self.unget();
                }
            }
            if digit_count > 0 {
                self.data[start..self.ix]
                    .parse()
                    .map_err(|_| SvgParseError::Wrong)
            } else {
                Err(SvgParseError::Wrong)
            }
        }

        fn get_flag(&mut self) -> Result<bool, SvgParseError> {
            self.skip_ws();
            match self.get_byte().ok_or(SvgParseError::UnexpectedEof)? {
                b'0' => Ok(false),
                b'1' => Ok(true),
                _ => Err(SvgParseError::Wrong),
            }
        }

        fn get_number_pair(&mut self) -> Result<Point, SvgParseError> {
            let x = self.get_number()?;
            self.opt_comma();
            let y = self.get_number()?;
            self.opt_comma();
            Ok(Point::new(x, y))
        }

        fn get_maybe_relative(&mut self, cmd: u8) -> Result<Point, SvgParseError> {
            let pt = self.get_number_pair()?;
            if cmd.is_ascii_lowercase() {
                Ok(self.last_pt + pt.to_vec2())
            } else {
                Ok(pt)
            }
        }
    }

    pub(super) fn parse_with_arc_tolerance(
        data: &str,
        arc_tolerance: f64,
    ) -> Result<BezPath, SvgParseError> {
        let mut lexer = Lexer::new(data);
        let mut path = BezPath::new();
        let mut last_cmd = 0;
        let mut last_ctrl = None;
        let mut first_pt = Point::ORIGIN;
        let mut implicit_moveto = None;

        while let Some(c) = lexer.get_cmd(last_cmd) {
            if c != b'm' && c != b'M' {
                if path.elements().is_empty() {
                    return Err(SvgParseError::UninitializedPath);
                }
                if let Some(pt) = implicit_moveto.take() {
                    path.move_to(pt);
                }
            }
            match c {
                b'm' | b'M' => {
                    implicit_moveto = None;
                    let pt = lexer.get_maybe_relative(c)?;
                    path.move_to(pt);
                    lexer.last_pt = pt;
                    first_pt = pt;
                    last_ctrl = Some(pt);
                    last_cmd = c - (b'M' - b'L');
                },
                b'l' | b'L' => {
                    let pt = lexer.get_maybe_relative(c)?;
                    path.line_to(pt);
                    lexer.last_pt = pt;
                    last_ctrl = Some(pt);
                    last_cmd = c;
                },
                b'h' | b'H' => {
                    let mut x = lexer.get_number()?;
                    lexer.opt_comma();
                    if c == b'h' {
                        x += lexer.last_pt.x;
                    }
                    let pt = Point::new(x, lexer.last_pt.y);
                    path.line_to(pt);
                    lexer.last_pt = pt;
                    last_ctrl = Some(pt);
                    last_cmd = c;
                },
                b'v' | b'V' => {
                    let mut y = lexer.get_number()?;
                    lexer.opt_comma();
                    if c == b'v' {
                        y += lexer.last_pt.y;
                    }
                    let pt = Point::new(lexer.last_pt.x, y);
                    path.line_to(pt);
                    lexer.last_pt = pt;
                    last_ctrl = Some(pt);
                    last_cmd = c;
                },
                b'q' | b'Q' => {
                    let p1 = lexer.get_maybe_relative(c)?;
                    let p2 = lexer.get_maybe_relative(c)?;
                    path.quad_to(p1, p2);
                    last_ctrl = Some(p1);
                    lexer.last_pt = p2;
                    last_cmd = c;
                },
                b't' | b'T' => {
                    let p1 = match last_ctrl {
                        Some(ctrl) => (2.0 * lexer.last_pt.to_vec2() - ctrl.to_vec2()).to_point(),
                        None => lexer.last_pt,
                    };
                    let p2 = lexer.get_maybe_relative(c)?;
                    path.quad_to(p1, p2);
                    last_ctrl = Some(p1);
                    lexer.last_pt = p2;
                    last_cmd = c;
                },
                b'c' | b'C' => {
                    let p1 = lexer.get_maybe_relative(c)?;
                    let p2 = lexer.get_maybe_relative(c)?;
                    let p3 = lexer.get_maybe_relative(c)?;
                    path.curve_to(p1, p2, p3);
                    last_ctrl = Some(p2);
                    lexer.last_pt = p3;
                    last_cmd = c;
                },
                b's' | b'S' => {
                    let p1 = match last_ctrl {
                        Some(ctrl) => (2.0 * lexer.last_pt.to_vec2() - ctrl.to_vec2()).to_point(),
                        None => lexer.last_pt,
                    };
                    let p2 = lexer.get_maybe_relative(c)?;
                    let p3 = lexer.get_maybe_relative(c)?;
                    path.curve_to(p1, p2, p3);
                    last_ctrl = Some(p2);
                    lexer.last_pt = p3;
                    last_cmd = c;
                },
                b'a' | b'A' => {
                    let radii = lexer.get_number_pair()?;
                    let x_rotation = lexer.get_number()?.to_radians();
                    lexer.opt_comma();
                    let large_arc = lexer.get_flag()?;
                    lexer.opt_comma();
                    let sweep = lexer.get_flag()?;
                    lexer.opt_comma();
                    let p = lexer.get_maybe_relative(c)?;
                    let svg_arc = SvgArc {
                        from: lexer.last_pt,
                        to: p,
                        radii: radii.to_vec2(),
                        x_rotation,
                        large_arc,
                        sweep,
                    };

                    match Arc::from_svg_arc(&svg_arc) {
                        Some(arc) => {
                            arc.to_cubic_beziers(arc_tolerance, |p1, p2, p3| {
                                path.curve_to(p1, p2, p3);
                            });
                        },
                        None => {
                            path.line_to(p);
                        },
                    }

                    last_ctrl = Some(p);
                    lexer.last_pt = p;
                    last_cmd = c;
                },
                b'z' | b'Z' => {
                    path.close_path();
                    lexer.last_pt = first_pt;
                    implicit_moveto = Some(first_pt);
                },
                _ => return Err(SvgParseError::UnknownCommand(c as char)),
            }
        }
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use euclid::default::{Point2D, Rect, Size2D, Transform2D};
    use fonts_traits::{FontData, FontDataAndIndex, FontIdentifier, LocalFontIdentifier};
    use pixels::SharedSnapshot;
    use servo_base::generic_channel;
    use style::Atom;
    use style::color::AbsoluteColor;

    use super::{
        CanvasCommand, CanvasFont, CompositionOptions, FillOrStrokeStyle, FillRule,
        GlyphAndPosition, LineCapStyle, LineJoinStyle, LineOptions, Path, SAFE_MAX_IPC_FDS,
        ShadowOptions, SurfaceStyle, TextRun,
    };

    fn test_font_identifier(name: &str) -> FontIdentifier {
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
        {
            FontIdentifier::Local(LocalFontIdentifier {
                path: Atom::from(name),
                face_index: 0,
                named_instance_index: 0,
            })
        }
        #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
        {
            let _ = name;
            unimplemented!("test helper only targets Unix/FreeType builds")
        }
    }

    fn make_text_run(id: u32, with_font_data: bool) -> TextRun {
        let data = with_font_data.then(|| FontDataAndIndex {
            data: FontData::from_vec(vec![0u8; 16]),
            index: 0,
        });
        TextRun {
            font: CanvasFont {
                identifier: test_font_identifier(&format!("font-{id}")),
                data,
            },
            pt_size: 14.0,
            glyphs_and_positions: vec![GlyphAndPosition {
                id,
                point: Point2D::new(id as f32, 0.0),
            }],
            advance: 8.0,
            bounds: Rect::new(Point2D::new(id as f64, 0.0), Size2D::new(8.0, 14.0)),
        }
    }

    fn make_surface_style() -> FillOrStrokeStyle {
        FillOrStrokeStyle::Surface(SurfaceStyle::new(
            SharedSnapshot::cleared(Size2D::new(2, 2)),
            Size2D::new(2, 2),
            true,
            true,
            Transform2D::identity(),
        ))
    }

    fn default_shadow() -> ShadowOptions {
        ShadowOptions {
            offset_x: 1.0,
            offset_y: 2.0,
            blur: 3.0,
            color: AbsoluteColor::BLACK,
        }
    }

    fn default_composition() -> CompositionOptions {
        CompositionOptions {
            alpha: 0.75,
            composition_operation: Default::default(),
        }
    }

    fn default_line_options() -> LineOptions {
        LineOptions {
            width: 2.0,
            cap_style: LineCapStyle::Round,
            join_style: LineJoinStyle::Bevel,
            miter_limit: 4.0,
            dash: vec![3.0, 1.0],
            dash_offset: 0.5,
        }
    }

    #[test]
    fn estimated_ipc_fds_accounts_for_all_fd_bearing_variants() {
        assert_eq!(CanvasCommand::Recreate(None).estimated_ipc_fds(), 0);
        assert_eq!(CanvasCommand::Destroy.estimated_ipc_fds(), 0);
        assert_eq!(CanvasCommand::PopClips(2).estimated_ipc_fds(), 0);
        assert_eq!(CanvasCommand::UpdateImage(None).estimated_ipc_fds(), 0);

        let draw_image = CanvasCommand::DrawImage(
            SharedSnapshot::cleared(Size2D::new(4, 4)),
            Rect::zero(),
            Rect::zero(),
            true,
            default_shadow(),
            default_composition(),
            Transform2D::identity(),
        );
        assert_eq!(draw_image.estimated_ipc_fds(), 1);

        let put_image_data = CanvasCommand::PutImageData(
            Rect::new(Point2D::zero(), Size2D::new(2, 2)),
            SharedSnapshot::cleared(Size2D::new(2, 2)),
        );
        assert_eq!(put_image_data.estimated_ipc_fds(), 1);

        let (tx, _rx) = generic_channel::channel::<SharedSnapshot>().unwrap();
        let get_image_data = CanvasCommand::GetImageData(None, tx);
        assert_eq!(get_image_data.estimated_ipc_fds(), 1);

        let fill_rect_color = CanvasCommand::FillRect(
            Rect::zero(),
            FillOrStrokeStyle::Color(AbsoluteColor::BLACK),
            default_shadow(),
            default_composition(),
            Transform2D::identity(),
        );
        assert_eq!(fill_rect_color.estimated_ipc_fds(), 0);

        let fill_rect_surface = CanvasCommand::FillRect(
            Rect::zero(),
            make_surface_style(),
            default_shadow(),
            default_composition(),
            Transform2D::identity(),
        );
        assert_eq!(fill_rect_surface.estimated_ipc_fds(), 1);

        let stroke_path_surface = CanvasCommand::StrokePath(
            Path::new(),
            make_surface_style(),
            default_line_options(),
            default_shadow(),
            default_composition(),
            Transform2D::identity(),
        );
        assert_eq!(stroke_path_surface.estimated_ipc_fds(), 1);

        let fill_path_surface = CanvasCommand::FillPath(
            make_surface_style(),
            Path::new(),
            FillRule::Nonzero,
            default_shadow(),
            default_composition(),
            Transform2D::identity(),
        );
        assert_eq!(fill_path_surface.estimated_ipc_fds(), 1);

        let fill_text = CanvasCommand::FillText(
            Rect::zero(),
            vec![
                make_text_run(1, true),
                make_text_run(2, false),
                make_text_run(3, true),
            ],
            make_surface_style(),
            default_shadow(),
            default_composition(),
            Transform2D::identity(),
        );
        // 2 runs with font data + 1 SurfaceStyle FD = 3 FDs.
        assert_eq!(fill_text.estimated_ipc_fds(), 3);

        let stroke_text = CanvasCommand::StrokeText(
            Rect::zero(),
            vec![make_text_run(4, true), make_text_run(5, true)],
            FillOrStrokeStyle::Color(AbsoluteColor::BLACK),
            default_line_options(),
            default_shadow(),
            default_composition(),
            Transform2D::identity(),
        );
        assert_eq!(stroke_text.estimated_ipc_fds(), 2);

        let batch = CanvasCommand::ProcessBatchMessages(vec![
            draw_image,
            put_image_data,
            get_image_data,
            fill_rect_surface,
            fill_text,
            stroke_text,
        ]);
        assert_eq!(batch.estimated_ipc_fds(), 1 + 1 + 1 + 1 + 3 + 2);
    }

    #[test]
    fn split_oversized_fill_text_with_surface_style_respects_budget_and_preserves_order() {
        let total_runs = 75u32;
        let runs: Vec<TextRun> = (0..total_runs).map(|id| make_text_run(id, true)).collect();
        let bounds = Rect::new(Point2D::new(10.0, 20.0), Size2D::new(300.0, 40.0));
        let transform = Transform2D::translation(5.0, 6.0);
        let cmd = CanvasCommand::FillText(
            bounds,
            runs,
            make_surface_style(),
            default_shadow(),
            default_composition(),
            transform,
        );
        assert_eq!(cmd.estimated_ipc_fds(), total_runs as usize + 1);

        let chunks = cmd.split_for_ipc_fd_budget(SAFE_MAX_IPC_FDS);
        // With SurfaceStyle (1 FD), each chunk can carry at most SAFE_MAX_IPC_FDS - 1 = 31 runs.
        // 75 runs -> 31 + 31 + 13 = 3 chunks.
        assert_eq!(chunks.len(), 3);

        let mut seen_glyph_ids = Vec::new();
        for chunk in &chunks {
            assert!(
                chunk.estimated_ipc_fds() <= SAFE_MAX_IPC_FDS,
                "chunk exceeded SAFE_MAX_IPC_FDS: {}",
                chunk.estimated_ipc_fds()
            );
            match chunk {
                CanvasCommand::FillText(b, chunk_runs, style, shadow, comp, tf) => {
                    assert_eq!(*b, bounds);
                    assert_eq!(style.estimated_ipc_fds(), 1);
                    assert_eq!(shadow.offset_x, 1.0);
                    assert_eq!(comp.alpha, 0.75);
                    assert_eq!(*tf, transform);
                    for run in chunk_runs {
                        seen_glyph_ids.push(run.glyphs_and_positions[0].id);
                    }
                },
                other => panic!("expected FillText chunk, got {other:?}"),
            }
        }
        let expected_ids: Vec<u32> = (0..total_runs).collect();
        assert_eq!(seen_glyph_ids, expected_ids);
    }

    #[test]
    fn split_oversized_stroke_text_with_mixed_runs_preserves_attributes_and_order() {
        // Interleave FD-bearing runs and 0-FD runs (total 40 FD runs + 20 local runs = 60 runs).
        let mut runs = Vec::new();
        for i in 0..60u32 {
            let has_fd = i % 3 != 0;
            runs.push(make_text_run(i, has_fd));
        }
        let bounds = Rect::new(Point2D::new(1.0, 2.0), Size2D::new(100.0, 25.0));
        let cmd = CanvasCommand::StrokeText(
            bounds,
            runs,
            FillOrStrokeStyle::Color(AbsoluteColor::BLACK),
            default_line_options(),
            default_shadow(),
            default_composition(),
            Transform2D::identity(),
        );
        assert_eq!(cmd.estimated_ipc_fds(), 40);

        let chunks = cmd.split_for_ipc_fd_budget(SAFE_MAX_IPC_FDS);
        assert_eq!(chunks.len(), 2);

        let mut seen_glyph_ids = Vec::new();
        for chunk in &chunks {
            assert!(chunk.estimated_ipc_fds() <= SAFE_MAX_IPC_FDS);
            match chunk {
                CanvasCommand::StrokeText(b, chunk_runs, style, line_opts, _, _, _) => {
                    assert_eq!(*b, bounds);
                    assert_eq!(style.estimated_ipc_fds(), 0);
                    assert_eq!(line_opts.width, 2.0);
                    assert_eq!(line_opts.dash, vec![3.0, 1.0]);
                    for run in chunk_runs {
                        seen_glyph_ids.push(run.glyphs_and_positions[0].id);
                    }
                },
                other => panic!("expected StrokeText chunk, got {other:?}"),
            }
        }
        let expected_ids: Vec<u32> = (0..60).collect();
        assert_eq!(seen_glyph_ids, expected_ids);
    }
}
