use smithay::{
    backend::renderer::{
        element::{
            Element, Id, Kind, RenderElement, UnderlyingStorage,
            memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
        },
        gles::{GlesError, GlesFrame, GlesRenderer},
        utils::{CommitCounter, DamageSet, OpaqueRegions},
    },
    utils::{Buffer, Physical, Point, Rectangle, Scale, Transform, user_data::UserDataMap},
};

/// The cursor was rasterized at its final output scale. All regions are already in pixels.
pub(crate) struct PhysicalCursorElement(MemoryRenderBufferRenderElement<GlesRenderer>);

impl PhysicalCursorElement {
    pub(crate) fn from_buffer(
        renderer: &mut GlesRenderer,
        origin: Point<i32, Physical>,
        buffer: &MemoryRenderBuffer,
    ) -> Result<Self, GlesError> {
        MemoryRenderBufferRenderElement::from_buffer(
            renderer,
            origin.to_f64(),
            buffer,
            None,
            None,
            None,
            Kind::Cursor,
        )
        .map(Self)
    }
}

impl Element for PhysicalCursorElement {
    fn id(&self) -> &Id {
        self.0.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.0.current_commit()
    }

    fn geometry(&self, _: Scale<f64>) -> Rectangle<i32, Physical> {
        self.0.geometry(1.0.into())
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        self.0.src()
    }

    fn transform(&self) -> Transform {
        self.0.transform()
    }

    fn damage_since(
        &self,
        _: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        self.0.damage_since(1.0.into(), commit)
    }

    fn opaque_regions(&self, _: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        self.0.opaque_regions(1.0.into())
    }

    fn alpha(&self) -> f32 {
        self.0.alpha()
    }

    fn kind(&self) -> Kind {
        self.0.kind()
    }
}

impl RenderElement<GlesRenderer> for PhysicalCursorElement {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        self.0.draw(frame, src, dst, damage, opaque_regions, cache)
    }

    fn underlying_storage(&self, renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        self.0.underlying_storage(renderer)
    }
}
