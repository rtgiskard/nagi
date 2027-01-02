use std::{cell::OnceCell, ptr};

use super::{FrameElement, PrivateElement};
use smithay::backend::allocator::{Buffer as _, format::FormatSet};
use smithay::backend::renderer::{
    element::{Element, Id, Kind, RenderElement, render_elements, solid::SolidColorRenderElement},
    utils::{CommitCounter, OpaqueRegions},
};
use smithay::reexports::wayland_server::protocol::{wl_buffer::WlBuffer, wl_shm::Format};
use smithay::utils::Scale;
use smithay::wayland::{dmabuf::get_dmabuf, shm};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, Blit, ContextId, ExportMem, Offscreen, Renderer, Texture, TextureFilter,
            damage::OutputDamageTracker,
            gles::{GlesError, GlesFrame, GlesMapping, GlesRenderer, GlesTexture},
        },
    },
    output::{Output, WeakOutput},
    utils::{Buffer, Physical, Rectangle, Size, Transform, user_data::UserDataMap},
};

render_elements! {
    CaptureElement<='a, GlesRenderer>;
    Visible = &'a FrameElement,
    Replacement = Box<Replacement>,
}

// Only changed elements need storage. Smithay forwards render traits through
// references but not Box. Both replacements use normal transform, full damage
// on commit and unit alpha; masks also supply occlusion, blurs need the cache.
render_elements! {
    Replacement<=GlesRenderer>;
    Mask = SolidColorRenderElement,
    Blur = super::blur::Blur,
}

impl CaptureElement<'_> {
    fn replacement(element: impl Into<Replacement>) -> Self {
        Self::Replacement(Box::new(element.into()))
    }
}

impl Element for Box<Replacement> {
    fn id(&self) -> &Id {
        (**self).id()
    }

    fn current_commit(&self) -> CommitCounter {
        (**self).current_commit()
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        (**self).src()
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        (**self).geometry(scale)
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        (**self).opaque_regions(scale)
    }

    fn is_framebuffer_effect(&self) -> bool {
        (**self).is_framebuffer_effect()
    }
}

impl RenderElement<GlesRenderer> for Box<Replacement> {
    fn capture_framebuffer(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        cache: &UserDataMap,
    ) -> Result<(), GlesError> {
        (**self).capture_framebuffer(frame, src, dst, cache)
    }

    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        (**self).draw(frame, src, dst, damage, opaque_regions, cache)
    }
}

// Only geometry changes affect the black replacement. Content commits stay
// private, and toggling privacy changes identity even at identical geometry.
fn mask(surface: &impl Element, scale: Scale<f64>) -> SolidColorRenderElement {
    black_rect(surface.id().namespaced(2), surface.geometry(scale))
}

fn black_rect(id: Id, rect: Rectangle<i32, Physical>) -> SolidColorRenderElement {
    SolidColorRenderElement::new(
        id,
        rect,
        CommitCounter::default(),
        [0., 0., 0., 1.],
        Kind::Unspecified,
    )
}

struct CaptureScene<'a> {
    display: &'a [FrameElement],
    elements: OnceCell<Option<Vec<CaptureElement<'a>>>>,
}

impl<'a> CaptureScene<'a> {
    fn filtered(&self, output: &Output, start: usize) -> Option<&[CaptureElement<'a>]> {
        self.elements
            .get_or_init(|| {
                if !self
                    .display
                    .iter()
                    .any(|e| matches!(e, FrameElement::Private(_)))
                {
                    return None;
                }
                let scale = output.current_scale().fractional_scale().into();
                let mut elements = Vec::with_capacity(self.display.len());
                for element in self.display {
                    elements.push(match element {
                        FrameElement::Private(PrivateElement::Surface(surface)) => {
                            CaptureElement::replacement(mask(surface, scale))
                        }
                        FrameElement::Private(PrivateElement::Rounded(surface)) => {
                            let (id, rect) = surface.capture_mask();
                            CaptureElement::replacement(black_rect(id, rect))
                        }
                        FrameElement::Private(_) => continue,
                        FrameElement::Blur(blur) => match blur.for_capture() {
                            Some(filtered) => CaptureElement::replacement(filtered),
                            None => CaptureElement::Visible(element),
                        },
                        _ => CaptureElement::Visible(element),
                    });
                }
                Some(elements)
            })
            .as_deref()
            .map(|items| &items[start..])
    }
}

fn valid_shm(buffer: &WlBuffer, size: Size<i32, Physical>) -> bool {
    matches!(
        shm::with_buffer_contents(buffer, |_, _, data| {
            matches!(data.format, Format::Xrgb8888 | Format::Argb8888)
                && data.width == size.w
                && data.height == size.h
                && data.stride / 4 >= size.w
        }),
        Ok(true)
    )
}

// Only advertise pairs that the renderer can both import and write. WLR
// negotiates a single fourcc, whereas EXT also negotiates its modifiers.
#[derive(Default)]
pub(crate) struct Formats {
    node: Option<smithay::backend::drm::DrmNode>,
    writable: FormatSet,
}

impl Formats {
    pub(crate) fn set(&mut self, node: Option<smithay::backend::drm::DrmNode>, formats: FormatSet) {
        self.node = node;
        self.writable = formats;
    }

    pub(crate) fn modifiers(&self, code: Fourcc) -> impl Iterator<Item = u64> + '_ {
        self.writable
            .iter()
            .filter(move |f| f.code == code)
            .map(|f| u64::from(f.modifier))
    }

    pub(crate) fn device(&self) -> Option<Vec<u8>> {
        self.node.map(|node| node.dev_id().to_ne_bytes().to_vec())
    }

    pub(crate) fn valid_buffer(
        &self,
        buffer: &WlBuffer,
        size: Size<i32, Physical>,
        dma: bool,
    ) -> bool {
        let Ok(dmabuf) = get_dmabuf(buffer) else {
            return valid_shm(buffer, size);
        };
        dma && dmabuf.size().w == size.w
            && dmabuf.size().h == size.h
            && dmabuf.flags().is_empty()
            && self.writable.contains(&dmabuf.format())
    }
}

// Allocate the large tracker only for a stream that actually requests pixels.
// A failed readback must not become the next successful frame's baseline.
#[derive(Default)]
pub(crate) struct History(Option<Box<Baseline>>);

struct Baseline {
    output: WeakOutput,
    region: Option<Rectangle<i32, Physical>>,
    background: [f32; 4],
    tracker: OutputDamageTracker,
}

// Owned by one output. Pending damage requests keep storage, not valid pixels.
#[derive(Default)]
pub(crate) struct Scratch([Option<Box<Target>>; 2]);

struct Target {
    texture: GlesTexture,
    context: ContextId<GlesTexture>,
    tracker: OutputDamageTracker,
}

// One output draw, including both capture protocols. The image is shared,
// not the clients' damage histories. A hidden cursor needs only one texture.
pub(crate) struct Batch<'a> {
    pub output: &'a Output,
    background: [f32; 4],
    window_size: Option<Size<i32, Physical>>,
    renderer: &'a mut GlesRenderer,
    scene: CaptureScene<'a>,
    cursor_count: usize,
    scratch: Scratch,
    slots: [Slot; 2],
    // Only the most recent readback, regardless of the number of requests.
    pixels: Option<Readback>,
}

#[derive(Clone, Copy, PartialEq)]
enum Slot {
    Unused,
    Waiting,
    Rendered,
}

struct Readback {
    start: usize,
    rect: Rectangle<i32, Physical>,
    mapping: GlesMapping,
}

impl<'a> Batch<'a> {
    pub(crate) fn new(
        output: &'a Output,
        renderer: &'a mut GlesRenderer,
        elements: &'a [FrameElement],
        cursor_count: usize,
        background: [f32; 4],
        previous: Scratch,
    ) -> Self {
        Self {
            output,
            background,
            window_size: None,
            renderer,
            scene: CaptureScene {
                display: elements,
                elements: OnceCell::new(),
            },
            cursor_count,
            scratch: previous,
            slots: [Slot::Unused; 2],
            pixels: None,
        }
    }

    // Windows use the owner's pixel density, but not its scanout transform.
    pub(crate) fn window(
        output: &'a Output,
        renderer: &'a mut GlesRenderer,
        elements: &'a [FrameElement],
        cursor_count: usize,
        size: Size<i32, Physical>,
    ) -> Self {
        Self {
            window_size: Some(size),
            ..Self::new(
                output,
                renderer,
                elements,
                cursor_count,
                [0., 0., 0., 1.],
                Scratch::default(),
            )
        }
    }

    fn target_size(&self) -> Size<i32, Buffer> {
        self.window_size
            .unwrap_or_else(|| self.output.current_mode().expect("configured output").size)
            .to_logical(1)
            .to_buffer(1, Transform::Normal)
    }

    pub(crate) fn finish(mut self) -> Scratch {
        for (index, state) in self.slots.into_iter().enumerate() {
            if state == Slot::Unused
                || (state == Slot::Waiting
                    && self.scratch.0[index].as_ref().is_some_and(|old| {
                        old.context != self.renderer.context_id()
                            || old.texture.size() != self.target_size()
                    }))
            {
                self.scratch.0[index] = None;
            }
        }
        self.scratch
    }

    fn tracker(&self) -> OutputDamageTracker {
        match self.window_size {
            Some(size) => OutputDamageTracker::new(
                size,
                self.output.current_scale().fractional_scale(),
                Transform::Normal,
            ),
            None => OutputDamageTracker::from_output(self.output),
        }
    }

    pub(crate) fn renderer(&mut self) -> &mut GlesRenderer {
        self.renderer
    }

    fn start(&self, cursor: bool) -> usize {
        if cursor { 0 } else { self.cursor_count }
    }

    // Damage is reported in output coordinates, readback in buffer coordinates.
    // None selects the whole output, including for rotated EXT streams.
    pub(crate) fn copy(
        &mut self,
        cursor: bool,
        rect: Rectangle<i32, Physical>,
        buffer: &WlBuffer,
        region: Option<Rectangle<i32, Physical>>,
        history: Option<&mut History>,
        wait: bool,
    ) -> crate::Result<bool> {
        let Some(History(last)) = history else {
            self.readback(cursor, rect, buffer)?;
            return Ok(true);
        };
        // Restore the tracker only on success (including an unchanged scene).
        let previous = last.take().filter(|base| base.output == *self.output);
        let check = wait
            && previous
                .as_ref()
                .is_some_and(|base| base.region == region && base.background == self.background);
        let mut base = previous.unwrap_or_else(|| {
            Box::new(Baseline {
                output: self.output.downgrade(),
                region,
                background: self.background,
                tracker: self.tracker(),
            })
        });
        {
            let start = self.start(cursor);
            let (damage, _) = match self.scene.filtered(self.output, start) {
                Some(items) => base.tracker.damage_output(1, items)?,
                None => base
                    .tracker
                    .damage_output(1, &self.scene.display[start..])?,
            };
            if check
                && !damage
                    .is_some_and(|rects| region.is_none_or(|r| rects.iter().any(|d| d.overlaps(r))))
            {
                let slot = &mut self.slots[usize::from(start != 0)];
                if *slot == Slot::Unused {
                    *slot = Slot::Waiting;
                }
                *last = Some(base);
                return Ok(false);
            }
        }
        base.region = region;
        base.background = self.background;
        self.readback(cursor, rect, buffer)?;
        *last = Some(base);
        Ok(true)
    }

    fn readback(
        &mut self,
        cursor: bool,
        rect: Rectangle<i32, Physical>,
        buffer: &WlBuffer,
    ) -> crate::Result<()> {
        let dma = get_dmabuf(buffer).ok();
        let start = self.start(cursor);
        let slot = usize::from(start != 0);
        if dma.is_none()
            && let Some(pixels) = &self.pixels
            && pixels.start == start
            && pixels.rect == rect
        {
            let bytes = self.renderer.map_texture(&pixels.mapping)?;
            return copy_shm_pixels(buffer, rect.size.w, rect.size.h, bytes);
        }
        let fresh = self.slots[slot] != Slot::Rendered;
        self.slots[slot] = Slot::Unused;
        let existing = self.scratch.0[slot].take();
        let mut image = if !fresh {
            existing.expect("rendered capture target")
        } else {
            let size = self.target_size();
            let context = self.renderer.context_id();
            match existing.filter(|old| old.context == context && old.texture.size() == size) {
                Some(old) => old,
                None => Box::new(Target {
                    texture: self.renderer.create_buffer(Fourcc::Argb8888, size)?,
                    context,
                    tracker: self.tracker(),
                }),
            }
        };
        let mut target = self.renderer.bind(&mut image.texture)?;
        if fresh {
            // Always repaint the filtered scene; retain only effect resources.
            let tracker = &mut image.tracker;
            let display = &self.scene.display[start..];
            let filtered = self.scene.filtered(self.output, start);
            match filtered {
                Some(items) => {
                    tracker.render_output(self.renderer, &mut target, 0, items, self.background)?
                }
                None => tracker.render_output(
                    self.renderer,
                    &mut target,
                    0,
                    display,
                    self.background,
                )?,
            };
        }
        if let Some(dma) = dma {
            // Never render a scene while its client-supplied destination may
            // also be sampled. Blit the filtered image, including for crops.
            // Smithay flushes the blit; linux-dmabuf uses implicit fences.
            let mut dma = dma.clone();
            let mut destination = self.renderer.bind(&mut dma)?;
            let _sync = self.renderer.blit(
                &target,
                &mut destination,
                rect,
                Rectangle::from_size(rect.size),
                TextureFilter::Nearest,
            )?;
            drop(target);
            self.scratch.0[slot] = Some(image);
            self.slots[slot] = Slot::Rendered;
            return Ok(());
        }
        self.pixels = None;
        let region = Rectangle::new(
            (rect.loc.x, rect.loc.y).into(),
            (rect.size.w, rect.size.h).into(),
        );
        let mapping = self
            .renderer
            .copy_framebuffer(&target, region, Fourcc::Argb8888)?;
        let bytes = self.renderer.map_texture(&mapping)?;
        copy_shm_pixels(buffer, rect.size.w, rect.size.h, bytes)?;
        drop(target);
        self.scratch.0[slot] = Some(image);
        self.slots[slot] = Slot::Rendered;
        self.pixels = Some(Readback {
            start,
            rect,
            mapping,
        });
        Ok(())
    }
}

/// Copy tightly packed XRGB/ARGB pixels into a client SHM buffer, honoring its
/// offset and stride. Rendering is deliberately kept outside this helper so
/// the caller can bind an independent capture target.
fn copy_shm_pixels(buffer: &WlBuffer, width: i32, height: i32, pixels: &[u8]) -> crate::Result<()> {
    if width <= 0 || height <= 0 {
        return Err("invalid capture size".into());
    }
    let row_len = usize::try_from(width)
        .map_err(|_| "invalid width")?
        .checked_mul(4)
        .ok_or("row overflow")?;
    let rows = usize::try_from(height).map_err(|_| "invalid height")?;
    if pixels.len() < row_len.checked_mul(rows).ok_or("buffer overflow")? {
        return Err("short capture pixels".into());
    }
    shm::with_buffer_contents_mut(buffer, |pool, pool_len, data| -> crate::Result<()> {
        if !matches!(data.format, Format::Xrgb8888 | Format::Argb8888) {
            return Err("unsupported SHM capture format".into());
        }
        if data.width != width
            || data.height != height
            || data.stride < row_len as i32
            || data.offset < 0
        {
            return Err("invalid SHM capture buffer".into());
        }
        let offset = usize::try_from(data.offset).map_err(|_| "invalid offset")?;
        let stride = usize::try_from(data.stride).map_err(|_| "invalid stride")?;
        let end = stride
            .checked_mul(rows - 1)
            .and_then(|v| v.checked_add(row_len))
            .and_then(|v| v.checked_add(offset))
            .ok_or("SHM buffer overflow")?;
        if end > pool_len {
            return Err("SHM buffer too small".into());
        }
        unsafe {
            if stride == row_len {
                ptr::copy_nonoverlapping(pixels.as_ptr(), pool.add(offset), row_len * rows);
                return Ok(());
            }
            for y in 0..rows {
                let destination = pool.add(offset + y * stride);
                ptr::copy_nonoverlapping(pixels.as_ptr().add(y * row_len), destination, row_len);
            }
        }
        Ok(())
    })??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use smithay::backend::renderer::element::solid::SolidColorBuffer;

    #[test]
    fn rotated_capture_keeps_mask_damage_in_output_coordinates() {
        // A 120x80 buffer rotated a quarter turn has a tall 80x120 output.
        // The mask is below the untransformed buffer's last row.
        let scale = Scale::from(1.25);
        let mut tracker = OutputDamageTracker::new((120, 80), scale, Transform::_90);
        let buffer = SolidColorBuffer::new((16, 8), [1., 0., 0., 1.]);
        let surface =
            SolidColorRenderElement::from_buffer(&buffer, (10, 95), scale, 1., Kind::Unspecified);
        let private = CaptureElement::replacement(mask(&surface, scale));
        assert_eq!(
            private.opaque_regions(scale).as_ref(),
            &[Rectangle::from_size(surface.geometry(scale).size)]
        );
        tracker.damage_output(0, &[surface]).unwrap();
        let damage = tracker.damage_output(1, &[private]).unwrap().0.unwrap();
        assert!(damage.iter().any(|r| r.contains((29, 104))));
        assert!(!damage.iter().any(|r| r.contains((95, 10))));
    }

    #[test]
    fn private_content_is_stable_but_moving_or_revealing_it_damages_capture() {
        let scale = Scale::from(1.5);
        let mut tracker = OutputDamageTracker::new((100, 100), scale, Transform::Normal);
        let mut buffer = SolidColorBuffer::new((8, 6), [1., 0., 0., 0.5]);
        let surface = |buffer: &SolidColorBuffer, x| {
            SolidColorRenderElement::from_buffer(buffer, (x, 5), scale, 1., Kind::Unspecified)
        };
        let first = mask(&surface(&buffer, 2), scale);
        assert_eq!(
            first.geometry(scale),
            Rectangle::new((2, 5).into(), (12, 9).into())
        );
        assert_eq!(first.color(), [0., 0., 0., 1.].into());
        tracker.damage_output(0, &[first]).unwrap();

        buffer.set_color([0., 1., 0., 1.]);
        let unchanged = mask(&surface(&buffer, 2), scale);
        assert!(tracker.damage_output(1, &[unchanged]).unwrap().0.is_none());

        let revealed = surface(&buffer, 40);
        let moved = mask(&revealed, scale);
        assert_ne!(revealed.id(), moved.id());
        let damage = tracker.damage_output(1, &[moved]).unwrap().0.unwrap();
        for x in [2, 40] {
            assert!(damage.iter().any(|area| area.contains((x, 5))));
        }
        assert!(tracker.damage_output(1, &[revealed]).unwrap().0.is_some());
    }
}
