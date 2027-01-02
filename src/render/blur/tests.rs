use super::*;
use smithay::backend::renderer::{
    damage::OutputDamageTracker,
    element::{Kind, render_elements, solid::SolidColorRenderElement},
};

render_elements! {
    Item<=GlesRenderer>;
    Layer=FrameElement,
    Block=SolidColorRenderElement,
}

fn effect(id: &Id, mask: Mask, output: Area) -> Item {
    let bounds = mask.bounds();
    Item::Layer(FrameElement::Blur(Blur::new(
        id.clone(),
        mask,
        footprint(bounds, 1.).intersection(output).unwrap(),
        None,
        1.,
        BackgroundEffect::default(),
    )))
}

fn block(id: &Id, area: Area, commit: usize) -> Item {
    let gray = if commit == 0 { 0. } else { 1. };
    Item::Block(SolidColorRenderElement::new(
        id.clone(),
        area,
        commit,
        [gray, gray, gray, 1.],
        Kind::Unspecified,
    ))
}

#[test]
fn backdrop_damage_reaches_the_mask_but_foreground_damage_does_not_recapture() {
    let output = Area::from_size((128, 80).into());
    let mut tracker = OutputDamageTracker::new(output.size, 1., Transform::Normal);
    let (panel, above, below) = (Id::new(), Id::new(), Id::new());
    let mut draw = |front, back, cutout| {
        let left = Area::new((20, 12).into(), (20 - cutout, 20).into());
        let right = Area::new((40, 12).into(), (20, 20).into());
        let items = [
            block(&above, Area::new((24, 14).into(), (2, 2).into()), front),
            effect(&panel, Mask::Parts(vec![left, right]), output),
            // Just outside the visible region but within filter range.
            block(&below, Area::new((18, 16).into(), (2, 2).into()), back),
        ];
        let (damage, states) = tracker.damage_output(1, &items).unwrap();
        let capture = states.states[items[1].id()].needs_capture;
        (damage.is_some(), capture)
    };
    assert_eq!(draw(0, 0, 0), (true, true));
    assert_eq!(draw(0, 0, 0), (false, false));
    assert_eq!(draw(1, 0, 0), (true, false));
    assert_eq!(draw(1, 1, 0), (true, true));
    // A region-only change with identical extents must invalidate the mask.
    assert_eq!(draw(1, 1, 4), (true, true));
    assert_eq!(draw(1, 1, 4), (false, false));
}

#[test]
fn projected_xray_excludes_corners_and_damages_on_radius_changes() {
    let card = Area::new((10, 20).into(), (140, 90).into());
    let mask = Area::new(card.loc, (60, 40).into());
    let capture = footprint(mask, 1.);
    let id = Id::new();
    let make = |radius| {
        let mut blur = Blur::new(
            id.clone(),
            Mask::Rect(mask),
            capture,
            Shape::corner_clip(card, radius, mask, capture),
            1.,
            BackgroundEffect {
                xray: true,
                ..Default::default()
            },
        );
        blur.background = Some(Backdrop::new(&[], 0, 1., [0.; 4]));
        blur
    };
    let rounded = make(16.5);
    let square = make(0.);
    let opaque = |blur: &Blur, x, y| {
        blur.opaque_regions(1.0.into())
            .iter()
            .any(|r| r.contains(Point::<i32, Physical>::from((x, y)) - capture.loc))
    };
    assert!(opaque(&square, 10, 20));
    assert!(!opaque(&rounded, 10, 20));
    assert!(opaque(&rounded, 32, 20));
    assert!(opaque(&rounded, 10, 40));
    assert!(!opaque(&rounded, 9, 40));
    assert_ne!(rounded.current_commit(), square.current_commit());
}

#[test]
fn unrelated_window_commits_only_refresh_framebuffer_blur() {
    let output = Area::from_size((160, 90).into());
    let panel = Id::new();
    let window = Id::new();
    let count = |xray| {
        let mut tracker = OutputDamageTracker::new(output.size, 1., Transform::Normal);
        let mut cached = None;
        let mut requests = 0;
        let mut passes = 0;
        for frame in 0..60 {
            let rect = Area::new((20, 10).into(), (60, 40).into());
            let mut blur = Blur::new(
                panel.clone(),
                Mask::Rect(rect),
                footprint(rect, 1.).intersection(output).unwrap(),
                None,
                1.,
                BackgroundEffect {
                    xray,
                    ..Default::default()
                },
            );
            if xray {
                // The background changes once while the window animates.
                let color = if frame < 30 { [0.; 4] } else { [1.; 4] };
                let background = Backdrop::new(&[], 0, 1., color);
                blur.commit = background.commit(blur.commit, blur.bounds);
                blur.background = Some(background);
            }
            let key = blur.xray_key(blur.bounds, Transform::Normal);
            let items = [
                Item::Layer(FrameElement::Blur(blur)),
                block(&window, output, frame),
            ];
            let (_, states) = tracker.damage_output(1, &items).unwrap();
            if states.states[items[0].id()].needs_capture {
                requests += 1;
                refresh(&mut cached, key, || {
                    passes += 1;
                    Ok::<_, ()>(())
                })
                .unwrap();
            }
        }
        (requests, passes)
    };
    assert_eq!(count(false), (60, 60));
    assert_eq!(count(true), (60, 2));
}

#[test]
fn rotation_failed_pass_and_framebuffer_overwrite_invalidate_xray() {
    let key = XrayKey {
        commit: 1.into(),
        dst: Area::from_size((80, 40).into()),
        transform: Transform::Normal,
    };
    let mut stored = Some(key);
    let rotated = XrayKey {
        transform: Transform::_180,
        ..key
    };
    assert!(refresh(&mut stored, Some(rotated), || Err(())).is_err());
    let mut passes = 0;
    for next in [Some(key), None, Some(key)] {
        refresh(&mut stored, next, || {
            passes += 1;
            Ok::<_, ()>(())
        })
        .unwrap();
    }
    assert_eq!(passes, 3);
}
