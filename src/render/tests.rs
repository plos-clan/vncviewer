use super::*;
use crate::frame::{Frame, ImageSize, Pixel, Rect as Patch};

fn paint(frame: Frame, window: [u32; 2], pixels: &mut [u32]) {
    let extent = Vec2::from(window.map(|n| n as f32));
    let bounds = Rect::from_min_size(Pos2::ZERO, extent);
    let desktop = Desktop::fit(frame, window);
    let previous = Layers {
        desktop: *desktop.transform.to(),
        overlay: Rect::NOTHING,
        changed: Damage::default(),
    };
    let scene = Scene {
        desktop: Some(desktop),
        overlay: None,
    };
    let layers = scene.measure(Some(&previous), bounds);
    let canvas = Canvas { pixels, bounds };
    scene.compose(canvas, layers.changed, &mut Resizer::new());
}

#[test]
fn damage_matches_full_repaint_at_fractional_scales() {
    let size = ImageSize::new(96, 54).unwrap();
    let patch = Patch {
        origin: [29, 17],
        size: ImageSize::new(67, 37).unwrap(),
    };
    let pattern = (0..size.area()).map(|n| {
        let x = (n % 96) as u8;
        let y = (n / 96) as u8;
        Pixel([x ^ y, x * 2, y * 3, 0])
    });
    let pixels = Arc::new(pattern.collect());
    let windows = [
        [96, 54],
        [48, 27],
        [64, 36],
        [37, 23],
        [117, 81],
        [192, 108],
    ];
    for window in windows {
        let len = (window[0] * window[1]) as usize;
        let mut actual = vec![0; len];
        let mut whole = actual.clone();
        let mut frame = Frame {
            size,
            pixels: Arc::clone(&pixels),
            damage: Damage::from(Patch::from(size)),
        };
        paint(frame.snapshot(), window, &mut actual);
        let data = Arc::make_mut(&mut frame.pixels);
        let [stride, _] = size.dimensions();
        let [width, height] = patch.size.dimensions();
        let region = &mut data[patch.offset(stride)..];
        for row in region.chunks_mut(stride).take(height) {
            row[..width].fill(Pixel([13, 92, 219, 255]));
        }
        frame.damage = Damage::from(patch);
        paint(frame.snapshot(), window, &mut actual);
        frame.damage = Damage::from(Patch::from(size));
        paint(frame.snapshot(), window, &mut whole);
        assert_eq!(actual, whole, "{window:?}");
    }
}

#[test]
fn scaled_stripes_keep_their_average_luminance() {
    let size = ImageSize::new(96, 54).unwrap();
    let stripes = [Pixel([0; 4]), Pixel([255; 4])];
    let mut frame = Frame {
        size,
        pixels: Arc::new(stripes.repeat(size.area() / 2)),
        damage: Damage::default(),
    };
    for width in [32, 48, 64] {
        let height = width * 9 / 16;
        let mut out = vec![0; (width * height) as usize];
        frame.damage = Damage::from(Patch::from(size));
        paint(frame.snapshot(), [width, height], &mut out);
        let row = &out[1..width as usize - 1];
        for &pixel in row {
            let [alpha, r, g, b] = pixel.to_be_bytes();
            assert_eq!([alpha, r, g], [0, b, b]);
            assert!(b.abs_diff(128) <= 15);
        }
    }
}

#[test]
fn closing_an_overlay_repairs_both_buffers() {
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::splat(128.0));
    let menu = Rect::from_min_size(Pos2::new(20.0, 23.0), Vec2::splat(10.0));
    let last = Layers {
        desktop: Rect::NOTHING,
        overlay: menu,
        changed: Damage::default(),
    };
    let scene = Scene {
        desktop: None,
        overlay: None,
    };
    let closed = scene.measure(Some(&last), screen);
    let next = scene.measure(Some(&closed), screen);
    assert_eq!(&closed.changed.regions[..], &[menu]);
    assert!(next.changed.regions.is_empty());
    let repair = next.repair(Some(&closed), 2, screen);
    assert_eq!(&repair.regions[..], &[menu]);
}

#[test]
fn premultiplied_channels_round_and_saturate_independently() {
    let background: u32 = 0x80ff_40c8;
    let foreground: u32 = 0x8090_a000;
    assert_eq!(blend(background, foreground), 0xc0ff_c064);
    assert_eq!(blend(background, 0x0000_00ff), 0x80ff_40ff);
    assert_eq!(blend(background, 0), background);
}
