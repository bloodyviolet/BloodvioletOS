//! Wayland clipboard selection and MIME data transfer for the focused client.
use std::sync::Mutex;
use wayland_server::protocol::{
    wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source, wl_surface,
};

use super::{
    Client, ClientId, Compositor, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
    Weak,
};

pub(crate) struct Clipboard {
    handle: DisplayHandle,
    devices: Vec<Weak<wl_data_device::WlDataDevice>>,
    focused: Option<ClientId>,
    selection: Option<Weak<wl_data_source::WlDataSource>>,
}

#[derive(Default)]
pub(super) struct Source(Mutex<SourceState>);

#[derive(Default)]
struct SourceState {
    mime_types: Vec<String>,
    used: bool,
}

pub(super) struct Offer {
    source: Weak<wl_data_source::WlDataSource>,
    mime_types: Vec<String>,
}

impl Clipboard {
    pub fn new(handle: DisplayHandle) -> Self {
        Self {
            handle,
            devices: Vec::new(),
            focused: None,
            selection: None,
        }
    }

    pub(super) fn focus(&mut self, surface: Option<&wl_surface::WlSurface>) {
        let focused = surface.and_then(Resource::client).map(|client| client.id());
        if focused != self.focused {
            self.focused = focused;
            self.notify();
        }
    }

    fn notify(&mut self) {
        self.devices.retain(Weak::is_alive);
        for device in self
            .devices
            .iter()
            .filter_map(|device| device.upgrade().ok())
        {
            self.announce(&device);
        }
    }

    fn announce(&self, device: &wl_data_device::WlDataDevice) {
        let Some(client) = device.client() else {
            return;
        };
        if self.focused.as_ref() != Some(&client.id()) {
            return;
        }
        let Some(source) = self
            .selection
            .as_ref()
            .and_then(|source| source.upgrade().ok())
        else {
            device.selection(None);
            return;
        };
        let mime_types = source
            .data::<Source>()
            .unwrap()
            .0
            .lock()
            .unwrap()
            .mime_types
            .clone();
        let Ok(offer) = client.create_resource::<wl_data_offer::WlDataOffer, _, Compositor>(
            &self.handle,
            device.version(),
            Offer {
                source: source.downgrade(),
                mime_types,
            },
        ) else {
            return;
        };
        device.data_offer(&offer);
        for mime in &offer.data::<Offer>().unwrap().mime_types {
            offer.offer(mime.clone());
        }
        device.selection(Some(&offer));
    }
}

impl GlobalDispatch<wl_data_device_manager::WlDataDeviceManager, ()> for Compositor {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<wl_data_device_manager::WlDataDeviceManager>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(resource, ());
    }
}

impl Dispatch<wl_data_device_manager::WlDataDeviceManager, ()> for Compositor {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &wl_data_device_manager::WlDataDeviceManager,
        request: wl_data_device_manager::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        use wl_data_device_manager::Request;
        match request {
            Request::CreateDataSource { id } => {
                init.init(id, Source::default());
            }
            Request::GetDataDevice { id, .. } => {
                let device = init.init(id, ());
                state.clipboard.devices.retain(Weak::is_alive);
                state.clipboard.devices.push(device.downgrade());
                state.clipboard.announce(&device);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for Compositor {
    fn request(
        state: &mut Self,
        client: &Client,
        device: &wl_data_device::WlDataDevice,
        request: wl_data_device::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        use wl_data_device::Request;
        let clipboard = &mut state.clipboard;
        match request {
            Request::SetSelection { source, .. }
                if clipboard.focused.as_ref() == Some(&client.id()) =>
            {
                let selection = source.as_ref().map(Resource::downgrade);
                if selection == clipboard.selection {
                    return;
                }
                if let Some(source) = &source {
                    let mut data = source.data::<Source>().unwrap().0.lock().unwrap();
                    if data.used {
                        device.post_error(
                            wl_data_device::Error::UsedSource,
                            "selection source has already been used",
                        );
                        return;
                    }
                    data.used = true;
                }
                if let Some(previous) = clipboard
                    .selection
                    .take()
                    .and_then(|old| old.upgrade().ok())
                {
                    previous.cancelled();
                }
                clipboard.selection = selection;
                clipboard.notify();
            }
            Request::StartDrag {
                source: Some(source),
                ..
            } => {
                let mut data = source.data::<Source>().unwrap().0.lock().unwrap();
                if !data.used {
                    data.used = true;
                    source.cancelled();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, Source> for Compositor {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &wl_data_source::WlDataSource,
        request: wl_data_source::Request,
        data: &Source,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        if let wl_data_source::Request::Offer { mime_type } = request {
            let mut data = data.0.lock().unwrap();
            if !data.used && !data.mime_types.contains(&mime_type) {
                data.mime_types.push(mime_type);
            }
        }
    }

    fn destroyed(
        state: &mut Self,
        _: ClientId,
        resource: &wl_data_source::WlDataSource,
        _: &Source,
    ) {
        let clipboard = &mut state.clipboard;
        if clipboard
            .selection
            .as_ref()
            .is_some_and(|source| source.id() == resource.id())
        {
            clipboard.selection = None;
            clipboard.notify();
        }
    }
}

impl Dispatch<wl_data_offer::WlDataOffer, Offer> for Compositor {
    fn request(
        state: &mut Self,
        client: &Client,
        _: &wl_data_offer::WlDataOffer,
        request: wl_data_offer::Request,
        offer: &Offer,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        if let wl_data_offer::Request::Receive { mime_type, fd } = request {
            use std::os::fd::AsFd;
            let clipboard = &state.clipboard;
            if clipboard.focused.as_ref() == Some(&client.id())
                && clipboard.selection.as_ref() == Some(&offer.source)
                && offer.mime_types.contains(&mime_type)
            {
                if let Ok(source) = offer.source.upgrade() {
                    source.send(mime_type, fd.as_fd());
                }
            }
        }
    }
}
