use crate::{DeviceIdentity, UsbIdentity};
use librewave_core::{DELIBERATE_ENDPOINTS, EndpointId};

pub const WIREPLUMBER_POLICY_FILE_NAME: &str = "80-librewave-wave3.conf";

pub const UDEV_POLICY_FILE_NAME: &str = "70-librewave-wave3.rules";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExactUsbProduct {
    identity: DeviceIdentity,
}

impl ExactUsbProduct {
    #[must_use]
    pub const fn wave3() -> Self {
        Self { identity: DeviceIdentity::wave3() }
    }

    #[must_use]
    pub const fn identity(self) -> DeviceIdentity {
        self.identity
    }

    #[must_use]
    pub const fn matches(self, observed: UsbIdentity) -> bool {
        let expected = self.identity.usb();
        expected.vendor_id == observed.vendor_id && expected.product_id == observed.product_id
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PolicyInstallScope {
    UserWirePlumberFragment,
    SystemUdevRules,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PolicyArtifactKind {
    WirePlumber,
    Udev,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PolicyArtifactSpec {
    pub kind: PolicyArtifactKind,
    pub scope: PolicyInstallScope,
    pub file_name: &'static str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OwnershipPrerequisite {
    WirePlumberSeries { major: u16, minor: u16 },
    PipeWireAvailable,
    SndUsbAudioBound,
    PolicyActive(PolicyArtifactKind),
    NormalModeDeviceAccessible,
    PhysicalAlsaCardUnmanaged,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PhysicalPcmOwner {
    LibreWaveDaemon,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PhysicalPcmAccess {
    DirectAlsa,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OwnershipStep {
    AdmitExactProduct,
    VerifyPhysicalCardUnmanaged,
    OpenCapturePcm,
    ConsumeCaptureFrames,
    ConfirmCaptureFrames,
    OpenPlaybackPcm,
    PublishCoreEndpoints,
    RestoreSoftwareRouting,
}

const POLICY_ARTIFACTS: [PolicyArtifactSpec; 2] = [
    PolicyArtifactSpec {
        kind: PolicyArtifactKind::WirePlumber,
        scope: PolicyInstallScope::UserWirePlumberFragment,
        file_name: WIREPLUMBER_POLICY_FILE_NAME,
    },
    PolicyArtifactSpec {
        kind: PolicyArtifactKind::Udev,
        scope: PolicyInstallScope::SystemUdevRules,
        file_name: UDEV_POLICY_FILE_NAME,
    },
];

const OWNERSHIP_PREREQUISITES: [OwnershipPrerequisite; 7] = [
    OwnershipPrerequisite::WirePlumberSeries { major: 0, minor: 5 },
    OwnershipPrerequisite::PipeWireAvailable,
    OwnershipPrerequisite::SndUsbAudioBound,
    OwnershipPrerequisite::PolicyActive(PolicyArtifactKind::WirePlumber),
    OwnershipPrerequisite::PolicyActive(PolicyArtifactKind::Udev),
    OwnershipPrerequisite::NormalModeDeviceAccessible,
    OwnershipPrerequisite::PhysicalAlsaCardUnmanaged,
];

const OWNERSHIP_STEPS: [OwnershipStep; 8] = [
    OwnershipStep::AdmitExactProduct,
    OwnershipStep::VerifyPhysicalCardUnmanaged,
    OwnershipStep::OpenCapturePcm,
    OwnershipStep::ConsumeCaptureFrames,
    OwnershipStep::ConfirmCaptureFrames,
    OwnershipStep::OpenPlaybackPcm,
    OwnershipStep::PublishCoreEndpoints,
    OwnershipStep::RestoreSoftwareRouting,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioOwnershipPlan {
    target: ExactUsbProduct,
}

impl AudioOwnershipPlan {
    #[must_use]
    pub const fn target(self) -> ExactUsbProduct {
        self.target
    }

    #[must_use]
    pub const fn physical_owner(self) -> PhysicalPcmOwner {
        PhysicalPcmOwner::LibreWaveDaemon
    }

    #[must_use]
    pub const fn physical_access(self) -> PhysicalPcmAccess {
        PhysicalPcmAccess::DirectAlsa
    }

    #[must_use]
    pub const fn prerequisites(self) -> &'static [OwnershipPrerequisite] {
        &OWNERSHIP_PREREQUISITES
    }

    #[must_use]
    pub const fn steps(self) -> &'static [OwnershipStep] {
        &OWNERSHIP_STEPS
    }

    #[must_use]
    pub const fn endpoints(self) -> &'static [EndpointId] {
        DELIBERATE_ENDPOINTS
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Wave3AudioPolicy {
    target: ExactUsbProduct,
}

impl Wave3AudioPolicy {
    #[must_use]
    pub const fn new() -> Self {
        Self { target: ExactUsbProduct::wave3() }
    }

    #[must_use]
    pub const fn artifacts(self) -> &'static [PolicyArtifactSpec] {
        &POLICY_ARTIFACTS
    }

    #[must_use]
    pub const fn ownership_plan(self) -> AudioOwnershipPlan {
        AudioOwnershipPlan { target: self.target }
    }

    #[must_use]
    pub fn render_wireplumber(self) -> String {
        let usb = self.target.identity().usb();
        format!(
            concat!(
                "monitor.alsa.rules = [\n",
                "  {{\n",
                "    matches = [\n",
                "      {{\n",
                "        device.vendor.id = \"{}\"\n",
                "        device.product.id = \"{}\"\n",
                "      }}\n",
                "    ]\n",
                "    actions = {{\n",
                "      update-props = {{\n",
                "        device.disabled = true\n",
                "      }}\n",
                "    }}\n",
                "  }}\n",
                "]\n"
            ),
            format_args!("{:#06x}", usb.vendor_id),
            format_args!("{:#06x}", usb.product_id)
        )
    }

    #[must_use]
    pub fn render_udev(self) -> String {
        let usb = self.target.identity().usb();
        format!(
            "SUBSYSTEM==\"usb\", ENV{{DEVTYPE}}==\"usb_device\", ATTR{{idVendor}}==\"{:04x}\", ATTR{{idProduct}}==\"{:04x}\", TAG+=\"uaccess\"\n",
            usb.vendor_id, usb.product_id
        )
    }
}

impl Default for Wave3AudioPolicy {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIREPLUMBER_GOLDEN: &str = include_str!("../tests/golden/80-librewave-wave3.conf");
    const UDEV_GOLDEN: &str = include_str!("../tests/golden/70-librewave-wave3.rules");

    #[test]
    fn renderers_match_reviewed_golden_files() {
        let policy = Wave3AudioPolicy::new();
        assert_eq!(policy.render_wireplumber(), WIREPLUMBER_GOLDEN);
        assert_eq!(policy.render_udev(), UDEV_GOLDEN);
    }

    #[test]
    fn exact_product_rejects_nearby_vendor_and_product_ids() {
        let target = ExactUsbProduct::wave3();
        assert!(target.matches(UsbIdentity::new(0x0fd9, 0x0070)));
        assert!(!target.matches(UsbIdentity::new(0x0fd8, 0x0070)));
        assert!(!target.matches(UsbIdentity::new(0x0fda, 0x0070)));
        assert!(!target.matches(UsbIdentity::new(0x0fd9, 0x006f)));
        assert!(!target.matches(UsbIdentity::new(0x0fd9, 0x0071)));
    }

    #[test]
    fn rendered_policy_has_no_broad_or_serial_match() {
        let policy = Wave3AudioPolicy::new();
        let wireplumber = policy.render_wireplumber();
        let udev = policy.render_udev();

        assert!(!wireplumber.contains('~'));
        assert!(!wireplumber.contains("node."));
        assert!(!wireplumber.contains("serial"));
        assert!(!wireplumber.contains("script"));
        assert!(!wireplumber.contains("lua"));
        assert!(!wireplumber.contains("wireplumber.components"));
        assert!(!udev.contains("MODE="));
        assert!(!udev.contains("bDeviceClass"));
        assert!(!udev.contains("bInterface"));
        assert!(!udev.contains("serial"));
    }

    #[test]
    fn ownership_plan_is_capture_first_and_uses_core_endpoints() {
        let plan = Wave3AudioPolicy::new().ownership_plan();
        assert_eq!(plan.physical_owner(), PhysicalPcmOwner::LibreWaveDaemon);
        assert_eq!(plan.physical_access(), PhysicalPcmAccess::DirectAlsa);
        assert_eq!(
            plan.prerequisites(),
            &[
                OwnershipPrerequisite::WirePlumberSeries { major: 0, minor: 5 },
                OwnershipPrerequisite::PipeWireAvailable,
                OwnershipPrerequisite::SndUsbAudioBound,
                OwnershipPrerequisite::PolicyActive(PolicyArtifactKind::WirePlumber),
                OwnershipPrerequisite::PolicyActive(PolicyArtifactKind::Udev),
                OwnershipPrerequisite::NormalModeDeviceAccessible,
                OwnershipPrerequisite::PhysicalAlsaCardUnmanaged,
            ]
        );
        assert_eq!(
            plan.steps(),
            &[
                OwnershipStep::AdmitExactProduct,
                OwnershipStep::VerifyPhysicalCardUnmanaged,
                OwnershipStep::OpenCapturePcm,
                OwnershipStep::ConsumeCaptureFrames,
                OwnershipStep::ConfirmCaptureFrames,
                OwnershipStep::OpenPlaybackPcm,
                OwnershipStep::PublishCoreEndpoints,
                OwnershipStep::RestoreSoftwareRouting,
            ]
        );
        assert_eq!(plan.endpoints(), DELIBERATE_ENDPOINTS);
    }

    #[test]
    fn setup_artifacts_are_stable_and_scoped() {
        assert_eq!(
            Wave3AudioPolicy::new().artifacts(),
            &[
                PolicyArtifactSpec {
                    kind: PolicyArtifactKind::WirePlumber,
                    scope: PolicyInstallScope::UserWirePlumberFragment,
                    file_name: "80-librewave-wave3.conf",
                },
                PolicyArtifactSpec {
                    kind: PolicyArtifactKind::Udev,
                    scope: PolicyInstallScope::SystemUdevRules,
                    file_name: "70-librewave-wave3.rules",
                },
            ]
        );
    }
}
