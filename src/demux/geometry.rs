//! How a video track's sample grid maps to a display, as the core
//! record ([`VideoGeometry`]), from the `Video` master's crop, display
//! size, interlacing and projection elements.
//!
//! The crate's own [`super::VideoGeometry`], [`super::VideoInterlacing`]
//! and [`super::Projection`] keep the elements as the file states them;
//! this is the one form every container shares.

use oxideav_core::Rational;
use oxideav_core::geometry::{CleanAperture, DisplayMatrix, Field, FieldOrder, VideoGeometry};

use super::{DisplayUnit, FlagInterlaced, ProjectionType, RawProjection, TrackEntry};

/// The geometry of a video track whose stream reports pictures of
/// `width` × `height`.
pub(super) fn video_geometry(
    t: &TrackEntry,
    width: Option<u32>,
    height: Option<u32>,
) -> VideoGeometry {
    let mut g = VideoGeometry::new();
    if let (Some(w), Some(h)) = (width, height) {
        (g.clean_aperture, g.pixel_aspect) = aperture_and_aspect(t, w, h);
    }
    if let Some((flag, order)) = t.interlacing_raw {
        g.field_order = field_order(flag, order);
    }
    g.display_matrix = t.projection_raw.as_ref().and_then(display_matrix);
    g
}

/// The `PixelCrop*` window (RFC 9559 §5.1.4.1.28.8..11), and the pixel
/// aspect ratio that shows it at `DisplayWidth` × `DisplayHeight`
/// (§5.1.4.1.28.12 / .13), the size of the cropped frame.
///
/// Crop and display size are stated against `PixelWidth` ×
/// `PixelHeight`. `width` × `height` may be smaller: the parameter
/// sets' cropping window, which cuts padding rows and columns off the
/// bottom and the right.
fn aperture_and_aspect(
    t: &TrackEntry,
    width: u32,
    height: u32,
) -> (Option<CleanAperture>, Option<Rational>) {
    let Some((top, bottom, left, right, display_w, display_h, unit)) = t.geometry_raw else {
        return (None, None);
    };
    // One axis: (offset, size left by the crop, of which delivered).
    // `None` when the crop leaves nothing.
    let axis = |coded: u64, before: u64, after: u64, delivered: u32| {
        let kept = coded.checked_sub(before)?.checked_sub(after)?;
        let before = u32::try_from(before).ok()?;
        let kept = u32::try_from(kept).ok()?;
        let visible = kept.min(delivered.checked_sub(before)?);
        (visible > 0).then_some((before, kept, visible))
    };
    let Some(((x, kept_w, w), (y, kept_h, h))) =
        axis(t.width, left, right, width).zip(axis(t.height, top, bottom, height))
    else {
        return (None, None);
    };
    let cropped = (x, y, w, h) != (0, 0, width, height);
    let aperture = cropped.then(|| CleanAperture::from_crop(width, height, x, y, w, h));

    // Zero stands for an absent element. In pixels, an absent one is
    // the size left by the crop; a size in centimetres or inches and a
    // ratio have no default, and a size in an unknown unit says nothing.
    let size = match (DisplayUnit::from_raw(unit), display_w, display_h) {
        (DisplayUnit::Pixels, 0, 0) => None,
        (DisplayUnit::Pixels, dw, dh) => Some((
            if dw == 0 { u64::from(kept_w) } else { dw },
            if dh == 0 { u64::from(kept_h) } else { dh },
        )),
        (
            DisplayUnit::Centimeters | DisplayUnit::Inches | DisplayUnit::DisplayAspectRatio,
            dw @ 1..,
            dh @ 1..,
        ) => Some((dw, dh)),
        _ => None,
    };
    let aspect = size.and_then(|(dw, dh)| {
        let (dw, dh) = (u32::try_from(dw).ok()?, u32::try_from(dh).ok()?);
        // A display size equal to the stated picture means square
        // pixels, also when the parameter sets crop that picture
        // further than the writer knew.
        if (dw, dh) == (kept_w, kept_h) {
            return Some(Rational::new(1, 1));
        }
        VideoGeometry::pixel_aspect_for_display(w, h, dw, dh)
    });
    (aperture, aspect)
}

/// `FlagInterlaced` / `FieldOrder` (§5.1.4.1.28.1 / .2). The two orders
/// Table 4 calls interleaved store the top field's line first,
/// whichever field is displayed first.
fn field_order(flag: u64, order: u64) -> FieldOrder {
    use super::FieldOrder as Stated;
    match FlagInterlaced::from_raw(flag) {
        FlagInterlaced::Progressive => FieldOrder::Progressive,
        FlagInterlaced::Interlaced => match Stated::from_raw(order) {
            Stated::Progressive => FieldOrder::Progressive,
            Stated::Tff | Stated::TffInterleaved => FieldOrder::TopFirst,
            Stated::Bff => FieldOrder::BottomFirst,
            Stated::BffInterleaved => FieldOrder::from_fields(Field::Bottom, Field::Top),
            _ => FieldOrder::Interlaced,
        },
        _ => FieldOrder::Unspecified,
    }
}

/// The display matrix a flat picture's `ProjectionPoseRoll` states
/// (§5.1.4.1.28.46): a counter-clockwise rotation in degrees. `None`
/// without a rotation, and for a pose that also turns or tilts the
/// picture out of its plane, which no matrix of this kind describes.
fn display_matrix(p: &RawProjection) -> Option<DisplayMatrix> {
    let flat = ProjectionType::from_raw(p.projection_type_raw) == ProjectionType::Rectangular;
    if !flat || p.pose_yaw != 0.0 || p.pose_pitch != 0.0 || !p.pose_roll.is_finite() {
        return None;
    }
    let (sin, cos) = (-p.pose_roll % 360.0).to_radians().sin_cos();
    // To the nearest 1/65536, so quarter turns come out exact.
    let fixed = |v: f64| (v * 65536.0).round() as i32;
    let (sin, cos) = (fixed(sin), fixed(cos));
    let m = DisplayMatrix::from_fixed([cos, sin, 0, -sin, cos, 0, 0, 0, 1 << 30]);
    (!m.is_identity()).then_some(m)
}
