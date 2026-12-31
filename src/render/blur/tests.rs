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
        id,
        mask,
        bounds,
        output,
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
