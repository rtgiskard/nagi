use super::{
    Area, Backdrop, Bind, CommitCounter, Frame, FrameContext, GlesError, GlesFrame, GlesTexture,
    Offscreen, Renderer, Source, Texture, Transform,
};
use smithay::{
    backend::allocator::Fourcc,
    output::Output,
    utils::{Buffer, Size},
};

const XRAY_AREA_LIMIT: i64 = 2;

pub fn budget_allows(used: i64, area: i64, output: i64) -> bool {
    used + area <= XRAY_AREA_LIMIT * output
}

#[derive(Clone, Copy, PartialEq)]
pub struct Key {
    pub(super) commit: CommitCounter,
    pub(super) dst: Area,
    pub(super) transform: Transform,
}

pub fn refresh<E>(
    stored: &mut Option<Key>,
    next: Option<Key>,
    render: impl FnOnce() -> Result<(), E>,
) -> Result<(), E> {
    if next.is_some() && *stored == next {
        return Ok(());
    }
    *stored = None;
    render()?;
    *stored = next;
    Ok(())
}

struct SharedBackdrop {
    context: smithay::backend::renderer::element::Id,
    key: CommitCounter,
    transform: Transform,
    texture: GlesTexture,
}

type SharedCache = std::cell::RefCell<Option<SharedBackdrop>>;

pub(super) fn copy_shared(
    frame: &mut GlesFrame<'_, '_>,
    output: &Output,
    background: &Backdrop,
    commit: Option<CommitCounter>,
    src: Area,
    half: Area,
    target: &mut GlesTexture,
) -> Result<(), GlesError> {
    let Some(mode) = output.current_mode() else {
        return Ok(());
    };
    let output_area = Area::from_size(output.current_transform().transform_size(mode.size));
    let full_src = frame
        .transformation()
        .transform_rect_in(output_area, &frame.output_size());
    let full_size: Size<i32, Buffer> =
        ((full_src.size.w + 1) / 2, (full_src.size.h + 1) / 2).into();
    let full_half = Area::from_size((full_size.w, full_size.h).into());
    let shared_key = commit.unwrap_or_default();
    let context = frame
        .egl_context()
        .user_data()
        .get::<super::Shader>()
        .unwrap()
        .1
        .clone();
    let shared = output.user_data().get_or_insert(SharedCache::default);
    let mut shared = shared.borrow_mut();
    if shared.as_ref().is_none_or(|cached| {
        cached.context != context
            || cached.key != shared_key
            || cached.transform != frame.transformation()
            || cached.texture.size() != full_size
    }) {
        let transform = frame.transformation();
        let texture = {
            let mut renderer = frame.renderer();
            renderer
                .as_mut()
                .create_buffer(Fourcc::Abgr8888, full_size)?
        };
        *shared = Some(SharedBackdrop {
            context,
            key: shared_key,
            transform,
            texture,
        });
        background.draw(
            frame,
            &mut shared.as_mut().unwrap().texture,
            full_half,
            output_area,
        )?;
    }
    let shared_texture = &shared.as_ref().unwrap().texture;
    let source = Source::new(
        (f64::from(src.loc.x) / 2., f64::from(src.loc.y) / 2.).into(),
        (f64::from(src.size.w) / 2., f64::from(src.size.h) / 2.).into(),
    );
    let mut renderer = frame.renderer();
    let renderer = renderer.as_mut();
    let mut target = renderer.bind(target)?;
    let mut pass = renderer.render(&mut target, half.size, Transform::Normal)?;
    pass.render_texture_from_to(
        shared_texture,
        source,
        half,
        &[half],
        &[],
        Transform::Normal,
        1.,
        None,
        &[],
    )?;
    let _ = pass.finish()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_bounds_replayed_area() {
        assert!(budget_allows(0, 2, 1));
        assert!(!budget_allows(2, 1, 1));
        assert!(budget_allows(0, 2, 2));
    }
}
