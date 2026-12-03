//! Handling of xdg foreign, which lets other clients name a window as the parent of their
//! surfaces.

use std::sync::OnceLock;

use sctk::reexports::client::globals::{BindError, GlobalList};
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::{delegate_dispatch, Connection, Dispatch, Proxy, QueueHandle};
use sctk::reexports::protocols::xdg::foreign::zv2::client::zxdg_exported_v2::{
    Event as ExportedEvent, ZxdgExportedV2,
};
use sctk::reexports::protocols::xdg::foreign::zv2::client::zxdg_exporter_v2::ZxdgExporterV2;

use sctk::globals::GlobalData;

use crate::platform_impl::wayland::state::WinitState;

/// Xdg foreign exporter.
#[derive(Debug)]
pub struct XdgExporterState {
    exporter: ZxdgExporterV2,
}

impl XdgExporterState {
    pub fn bind(
        globals: &GlobalList,
        queue_handle: &QueueHandle<WinitState>,
    ) -> Result<Self, BindError> {
        let exporter = globals.bind(queue_handle, 1..=1, GlobalData)?;
        Ok(Self { exporter })
    }

    /// Export a toplevel's surface. The compositor sends the export's handle right away.
    pub fn export_toplevel(
        &self,
        surface: &WlSurface,
        queue_handle: &QueueHandle<WinitState>,
    ) -> ZxdgExportedV2 {
        self.exporter.export_toplevel(surface, queue_handle, XdgExportedData::default())
    }
}

/// The data associated with an export.
#[derive(Default)]
pub struct XdgExportedData {
    /// The handle the compositor sent for the export.
    handle: OnceLock<String>,
}

impl XdgExportedData {
    /// The export's handle, or `None` before the compositor has sent it.
    pub fn handle(&self) -> Option<String> {
        self.handle.get().cloned()
    }
}

impl Dispatch<ZxdgExporterV2, GlobalData, WinitState> for XdgExporterState {
    fn event(
        _: &mut WinitState,
        _: &ZxdgExporterV2,
        _: <ZxdgExporterV2 as Proxy>::Event,
        _: &GlobalData,
        _: &Connection,
        _: &QueueHandle<WinitState>,
    ) {
        // No events.
    }
}

impl Dispatch<ZxdgExportedV2, XdgExportedData, WinitState> for XdgExporterState {
    fn event(
        _: &mut WinitState,
        _: &ZxdgExportedV2,
        event: <ZxdgExportedV2 as Proxy>::Event,
        data: &XdgExportedData,
        _: &Connection,
        _: &QueueHandle<WinitState>,
    ) {
        if let ExportedEvent::Handle { handle } = event {
            let _ = data.handle.set(handle);
        }
    }
}

delegate_dispatch!(WinitState: [ZxdgExporterV2: GlobalData] => XdgExporterState);
delegate_dispatch!(WinitState: [ZxdgExportedV2: XdgExportedData] => XdgExporterState);
