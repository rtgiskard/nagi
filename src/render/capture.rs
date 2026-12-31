use std::ptr;

use smithay::reexports::wayland_server::protocol::{wl_buffer::WlBuffer, wl_shm::Format};
use smithay::wayland::shm;
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, ExportMem, Offscreen,
            damage::OutputDamageTracker,
            gles::{GlesRenderer, GlesTexture},
        },
    },
    output::Output,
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

// One output draw, including both capture protocols. The image is shared,
// not the clients' damage histories. A hidden cursor needs only one texture.
pub(crate) struct Batch<'a> {
    pub output: &'a Output,
    pub background: [f32; 4],
    renderer: &'a mut GlesRenderer,
    elements: &'a [super::FrameElement],
    cursor_count: usize,
    textures: [Option<GlesTexture>; 2],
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
        }
    }

    fn start(&self, cursor: bool) -> usize {
        if cursor { 0 } else { self.cursor_count }
    }

    pub(crate) fn elements(&self, cursor: bool) -> &'a [super::FrameElement] {
        &self.elements[self.start(cursor)..]
    }

    pub(crate) fn copy(
        &mut self,
        cursor: bool,
        rect: Rectangle<i32, Physical>,
        buffer: &WlBuffer,
    ) -> crate::Result<()> {
        let start = self.start(cursor);
        let slot = &mut self.textures[usize::from(start != 0)];
        let result = render(
            self.renderer,
            self.output,
            &self.elements[start..],
            self.background,
            slot,
            rect,
            buffer,
        );
        if result.is_err() {
            *slot = None;
        }
        result
    }
}

fn render(
    renderer: &mut GlesRenderer,
    output: &Output,
    elements: &[super::FrameElement],
    background: [f32; 4],
    texture: &mut Option<GlesTexture>,
    rect: Rectangle<i32, Physical>,
    buffer: &WlBuffer,
) -> crate::Result<()> {
    // Requests with the same cursor mode share one rendered offscreen frame.
    let fresh = texture.is_none();
    let texture = match texture {
        Some(texture) => texture,
        None => {
            let size = output.current_mode().ok_or("missing capture mode")?.size;
            let size = size.to_logical(1).to_buffer(1, Transform::Normal);
            texture.insert(renderer.create_buffer(Fourcc::Argb8888, size)?)
        }
    };
    let mut target = renderer.bind(texture)?;
    if fresh {
        OutputDamageTracker::from_output(output).render_output(
            renderer,
            &mut target,
            0,
            elements,
            background,
        )?;
    }
    let region = Rectangle::new(
        (rect.loc.x, rect.loc.y).into(),
        (rect.size.w, rect.size.h).into(),
    );
    let mapping = renderer.copy_framebuffer(&target, region, Fourcc::Argb8888)?;
    let bytes = renderer.map_texture(&mapping)?;
    copy_shm_pixels(buffer, rect.size.w, rect.size.h, bytes)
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
