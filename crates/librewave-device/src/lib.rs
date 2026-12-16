#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use core::fmt;

pub use librewave_protocol::{
    ApiVersion, CodecError, DeviceModel, SchemaError, SetupError, SetupPacket,
};

mod session;
mod transaction;

pub use session::{
    CONTROL_TRANSFER_TIMEOUT, ReadOnlyTransport, SessionError, SessionSchemaError, TransportError,
    Wave3RefreshOutcome, Wave3Session, Wave3WriteState, probe_wave3,
};
pub use transaction::{
    ControlWriteRequest, ControlWriteTransport, RestorationOutcome, TransactionError,
    TransactionOutcome, TransactionPhase,
};

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct UsbIdentity {
    pub vendor_id: u16,
    pub product_id: u16,
}

impl UsbIdentity {
    #[must_use]
    pub const fn new(vendor_id: u16, product_id: u16) -> Self {
        Self { vendor_id, product_id }
    }
}

impl fmt::Display for UsbIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:04x}:{:04x}", self.vendor_id, self.product_id)
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct DeviceIdentity {
    usb: UsbIdentity,
    model: DeviceModel,
}

impl DeviceIdentity {
    #[must_use]
    pub const fn wave3() -> Self {
        Self { usb: UsbIdentity::new(0x0fd9, 0x0070), model: DeviceModel::Wave3 }
    }

    #[must_use]
    pub const fn usb(&self) -> UsbIdentity {
        self.usb
    }

    #[must_use]
    pub const fn model(&self) -> DeviceModel {
        self.model
    }
}

impl fmt::Display for DeviceIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} ({})", self.model, self.usb)
    }
}
