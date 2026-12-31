use std::ptr;

use smithay::reexports::wayland_server::protocol::{wl_buffer::WlBuffer, wl_shm::Format};
use smithay::wayland::shm;
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, ExportMem, Offscreen,
            damage::OutputDamageTracker,
            gles::{GlesMapping, GlesRenderer, GlesTexture},
        },
    },
    output::{Output, WeakOutput},
    utils::{Physical, Rectangle, Size, Transform},
};

pub(crate) fn valid_shm(buffer: &WlBuffer, size: Size<i32, Physical>) -> bool {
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

// One output draw, including both capture protocols. The image is shared,
// not the clients' damage histories. A hidden cursor needs only one texture.
pub(crate) struct Batch<'a> {
    pub output: &'a Output,
    background: [f32; 4],
    renderer: &'a mut GlesRenderer,
    elements: &'a [super::FrameElement],
    cursor_count: usize,
    textures: [Option<GlesTexture>; 2],
    // Only the most recent readback, regardless of the number of requests.
    pixels: Option<Readback>,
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
        elements: &'a [super::FrameElement],
        cursor_count: usize,
        background: [f32; 4],
    ) -> Self {
        Self {
            output,
            background,
            renderer,
            elements,
            cursor_count,
            textures: [None, None],
            pixels: None,
        }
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
            self.readback(cursor, rect, buffer, None)?;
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
                tracker: OutputDamageTracker::from_output(self.output),
            })
        });
        if check {
            let elements = &self.elements[self.start(cursor)..];
            let (damage, _) = base.tracker.damage_output(1, elements)?;
            if !damage
                .is_some_and(|rects| region.is_none_or(|r| rects.iter().any(|d| d.overlaps(r))))
            {
                *last = Some(base);
                return Ok(false);
            }
        } else {
            base.region = region;
            base.background = self.background;
        }
        self.readback(cursor, rect, buffer, (!check).then_some(&mut base.tracker))?;
        *last = Some(base);
        Ok(true)
    }

    fn readback(
        &mut self,
        cursor: bool,
        rect: Rectangle<i32, Physical>,
        buffer: &WlBuffer,
        baseline: Option<&mut OutputDamageTracker>,
    ) -> crate::Result<()> {
        let start = self.start(cursor);
        let elements = &self.elements[start..];
        let slot = &mut self.textures[usize::from(start != 0)];
        // Sharing pixels never shares damage history. Damage-only updates
        // don't refresh Smithay's effect cache, so render blur on scratch.
        let mut baseline = baseline;
        if let Some(tracker) = baseline.take_if(|_| {
            slot.is_some()
                || elements
                    .iter()
                    .any(|e| matches!(e, super::FrameElement::Blur(_)))
        }) {
            tracker.damage_output(0, elements)?;
        }
        if let Some(pixels) = &self.pixels
            && pixels.start == start
            && pixels.rect == rect
        {
            let bytes = self.renderer.map_texture(&pixels.mapping)?;
            return copy_shm_pixels(buffer, rect.size.w, rect.size.h, bytes);
        }
        self.pixels = None;
        let fresh = slot.is_none();
        let mut texture = match slot.take() {
            Some(texture) => texture,
            None => {
                let size = self
                    .output
                    .current_mode()
                    .ok_or("missing capture mode")?
                    .size;
                let size = size.to_logical(1).to_buffer(1, Transform::Normal);
                self.renderer.create_buffer(Fourcc::Argb8888, size)?
            }
        };
        let mut target = self.renderer.bind(&mut texture)?;
        if fresh {
            let mut scratch;
            let tracker = match baseline {
                Some(tracker) => tracker,
                None => {
                    scratch = OutputDamageTracker::from_output(self.output);
                    &mut scratch
                }
            };
            tracker.render_output(self.renderer, &mut target, 0, elements, self.background)?;
        }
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
        *slot = Some(texture);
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
pub(crate) fn copy_shm_pixels(
    buffer: &WlBuffer,
    width: i32,
    height: i32,
    pixels: &[u8],
) -> crate::Result<()> {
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
                ptr::copy_nonoverlapping(
                    pixels.as_ptr().add(y * row_len),
                    pool.add(offset + y * stride),
                    row_len,
                );
            }
        }
        Ok(())
    })??;
    Ok(())
}
