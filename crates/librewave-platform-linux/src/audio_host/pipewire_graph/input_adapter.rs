use super::super::pipewire_filter_ffi::result_code;
use super::{AdapterPortMode, EndpointPlan, GraphError, adapter_properties};
use pipewire::{self as pw, sys};
use std::num::NonZeroU32;
use std::ptr::{self, NonNull};

struct LocalNode(NonNull<sys::pw_impl_node>);

impl Drop for LocalNode {
    fn drop(&mut self) {
        // SAFETY: The adapter factory transferred this node to us. Its export is gone.
        unsafe { sys::pw_impl_node_destroy(self.0.as_ptr()) }
    }
}

pub(super) struct InputAdapter {
    node: LocalNode,
    proxy: NonNull<sys::pw_proxy>,
    _core: pw::core::CoreRc,
}

impl InputAdapter {
    pub(super) fn new(
        core: &pw::core::CoreRc,
        plan: &EndpointPlan,
        quantum: NonZeroU32,
        mode: AdapterPortMode,
    ) -> Result<Self, GraphError> {
        let mut properties = adapter_properties(plan, false, quantum, mode);
        properties.insert("object.register", "false");
        let ty = sys::PW_TYPE_INTERFACE_Node.as_ptr().cast();
        // SAFETY: The core owns the context and keeps its factory live on this control thread.
        let factory = unsafe {
            sys::pw_context_find_factory(
                sys::pw_core_get_context(core.as_raw_ptr()),
                c"adapter".as_ptr(),
            )
        };
        if factory.is_null() {
            return Err(GraphError::PipeWire("PipeWire adapter factory unavailable".into()));
        }
        // SAFETY: The local adapter consumes properties and returns a node for this interface.
        let raw = unsafe {
            sys::pw_impl_factory_create_object(
                factory,
                ptr::null_mut(),
                ty,
                sys::PW_VERSION_NODE,
                properties.into_raw(),
                0,
            )
        };
        let node = LocalNode(NonNull::new(raw.cast()).ok_or_else(|| {
            GraphError::PipeWire(format!(
                "create input adapter: {}",
                std::io::Error::last_os_error()
            ))
        })?);
        // SAFETY: The factory returned a live local node on this context.
        let result = unsafe { sys::pw_impl_node_set_active(node.0.as_ptr(), true) };
        result_code(result, "activate input adapter").map_err(GraphError::PipeWire)?;
        // SAFETY: We own the node and keep it and the core alive until after the export is destroyed.
        let proxy = unsafe { sys::pw_core_export(core.as_raw_ptr(), ty, ptr::null(), raw, 0) };
        let proxy = NonNull::new(proxy).ok_or_else(|| {
            GraphError::PipeWire(format!(
                "export input adapter: {}",
                std::io::Error::last_os_error()
            ))
        })?;
        Ok(Self { node, proxy, _core: core.clone() })
    }

    pub(super) fn rename(&self, description: &str) -> Result<(), GraphError> {
        let props = pw::properties::properties! { *pw::keys::NODE_DESCRIPTION => description };
        // SAFETY: The node and the dictionary remain live through this synchronous update.
        let result = unsafe {
            sys::pw_impl_node_update_properties(
                self.node.0.as_ptr(),
                &raw const props.as_raw().dict,
            )
        };
        result_code(result, "rename input adapter").map_err(GraphError::PipeWire)
    }
}

impl Drop for InputAdapter {
    fn drop(&mut self) {
        // SAFETY: This is the sole export handle. The local node and core outlive this call.
        unsafe { sys::pw_proxy_destroy(self.proxy.as_ptr()) }
    }
}
