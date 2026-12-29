use crate::state::Nagi;
use smithay::{
    input::{
        SeatHandler,
        pointer::{CursorIcon, CursorImageStatus},
    },
    reexports::{
        wayland_protocols::wp::{
            cursor_shape::v1::server::{
                wp_cursor_shape_device_v1::{
                    self as device, Shape, WpCursorShapeDeviceV1 as Device,
                },
                wp_cursor_shape_manager_v1::{self as manager, WpCursorShapeManagerV1 as Manager},
            },
            tablet::zv2::server::zwp_tablet_tool_v2::ZwpTabletToolV2,
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum, Weak,
        },
    },
};

// The wire enum starts at one. Keep the theme loader and protocol mapping
// on the same set of shapes; the last two were added in version 2.
pub(crate) const ICONS: [CursorIcon; 36] = {
    use CursorIcon::*;
    [
        Default,
        ContextMenu,
        Help,
        Pointer,
        Progress,
        Wait,
        Cell,
        Crosshair,
        Text,
        VerticalText,
        Alias,
        Copy,
        Move,
        NoDrop,
        NotAllowed,
        Grab,
        Grabbing,
        EResize,
        NResize,
        NeResize,
        NwResize,
        SResize,
        SeResize,
        SwResize,
        WResize,
        EwResize,
        NsResize,
        NeswResize,
        NwseResize,
        ColResize,
        RowResize,
        AllScroll,
        ZoomIn,
        ZoomOut,
        DndAsk,
        AllResize,
    ]
};

fn icon(shape: WEnum<Shape>, version: u32) -> Option<CursorIcon> {
    let WEnum::Value(shape) = shape else {
        return None;
    };
    if version < 2 && matches!(shape, Shape::DndAsk | Shape::AllResize) {
        return None;
    }
    ICONS.get(shape as usize - 1).copied()
}

// Nagi owns the tablet bindings and their proximity serials, rather than
// using Smithay's tablet tool resources. The pointer is permanent on seat0.
enum Target {
    Pointer,
    Tool(Weak<ZwpTabletToolV2>),
}

pub(crate) fn register(display: &DisplayHandle) {
    display.create_global::<Nagi, Manager, _>(2, ());
}

impl GlobalDispatch<Manager, ()> for Nagi {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        id: New<Manager>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(id, ());
    }
}

impl Dispatch<Manager, ()> for Nagi {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &Manager,
        request: manager::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            manager::Request::GetPointer {
                cursor_shape_device,
                ..
            } => {
                init.init(cursor_shape_device, Target::Pointer);
            }
            manager::Request::GetTabletToolV2 {
                cursor_shape_device,
                tablet_tool,
            } => {
                init.init(cursor_shape_device, Target::Tool(tablet_tool.downgrade()));
            }
            _ => {}
        }
    }
}

impl Dispatch<Device, Target> for Nagi {
    fn request(
        state: &mut Self,
        _: &Client,
        device: &Device,
        request: device::Request,
        target: &Target,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let device::Request::SetShape { serial, shape } = request else {
            return;
        };
        let Some(icon) = icon(shape, device.version()) else {
            device.post_error(device::Error::InvalidShape, "invalid cursor shape");
            return;
        };
        match target {
            Target::Pointer => {
                let pointer = state.seat.get_pointer().expect("seat pointer");
                if pointer.last_enter() == Some(serial.into())
                    && pointer
                        .current_focus()
                        .is_some_and(|surface| surface.id().same_client_as(&device.id()))
                {
                    state.cursor_image(&state.seat.clone(), CursorImageStatus::Named(icon));
                }
            }
            Target::Tool(tool) => {
                if let Ok(tool) = tool.upgrade() {
                    state.set_tool_shape(&tool, serial, icon);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_shape_versions_and_resize_directions() {
        for (shape, expected) in [
            (Shape::Text, CursorIcon::Text),
            (Shape::NeResize, CursorIcon::NeResize),
            (Shape::SwResize, CursorIcon::SwResize),
            (Shape::NwseResize, CursorIcon::NwseResize),
            (Shape::ZoomOut, CursorIcon::ZoomOut),
        ] {
            assert_eq!(icon(WEnum::Value(shape), 1), Some(expected));
        }
        for (shape, expected) in [
            (Shape::DndAsk, CursorIcon::DndAsk),
            (Shape::AllResize, CursorIcon::AllResize),
        ] {
            assert_eq!(icon(WEnum::Value(shape), 1), None);
            assert_eq!(icon(WEnum::Value(shape), 2), Some(expected));
        }
        assert_eq!(icon(WEnum::Unknown(0), 2), None);
    }
}
