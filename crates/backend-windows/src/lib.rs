//! windows stub (PLAN.md M9/M10). The phone link here is the OS inbox RNDIS driver (no userspace engine), so
//! `LinkEngine = NoEngine`. Every live method returns `Unsupported` until the milestone lands.

use platform::*;
use tokio::sync::{mpsc, watch};

#[derive(Debug, Default)]
pub struct WinBackend;

pub struct InboxLink {
    rx: watch::Receiver<PhoneLinkState>,
}

impl PhoneLinkHandle for InboxLink {
    fn ifname(&self) -> &str {
        ""
    }
    fn state(&self) -> watch::Receiver<PhoneLinkState> {
        self.rx.clone()
    }
    fn transferable_fds(&self) -> std::io::Result<Vec<PlatformFd>> {
        Ok(Vec::new())
    }
}

const NA: BackendError = BackendError::Unsupported("windows backend is a stub (PLAN.md M9/M10)");

impl PlatformBackend for WinBackend {
    type PhoneLink = InboxLink;
    type LinkEngine = NoEngine;

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            creates_access_point: AccessPointMode::Supervised,
            provides_dhcp: true,
            has_carrier: false,
            lid_closed_mode: true,
            privilege_model: PrivilegeModel::WindowsService,
            phone_link: PhoneLinkKind::InboxDriver,
        }
    }
    fn subscribe(&self) -> mpsc::Receiver<PlatformEvent> {
        mpsc::channel(1).1
    }
    async fn bind_dns(&self, _: &DnsSocketSpec) -> Result<BoundDns> {
        Err(NA)
    }
    async fn set_ip_forwarding(&self, _: bool) -> Result<()> {
        Err(NA)
    }
    async fn open_phone_link(&self, _: &PhoneLinkSpec) -> Result<InboxLink> {
        Err(NA)
    }
    async fn close_phone_link(&self, _: InboxLink) -> Result<()> {
        Ok(())
    }
    async fn install_uplink(&self, _: &UplinkSpec) -> Result<UplinkToken> {
        Err(NA)
    }
    async fn remove_uplink(&self, _: UplinkToken) -> Result<()> {
        Ok(())
    }
    async fn vpn_primary_active(&self) -> Result<bool> {
        Ok(false)
    }
    async fn lan_status(&self, _: &LanSpec) -> Result<LanStatus> {
        Err(NA)
    }
    async fn repair_lan(&self, _: &LanSpec, _: RepairAction) -> Result<()> {
        Err(NA)
    }
    async fn ensure_carrier(&self, _: &CarrierSpec) -> Result<CarrierToken> {
        Ok(CarrierToken { service_id: String::new(), outcome: CarrierOutcome::AlreadyEnabled })
    }
    async fn disable_carrier(&self, _: &CarrierSpec) -> Result<()> {
        Ok(())
    }
    async fn delete_carrier(&self, _: &CarrierSpec) -> Result<()> {
        Ok(())
    }
    async fn attach_wired(&self, _: &LanSpec) -> Result<()> {
        Err(NA)
    }
    async fn restore_wired_standalone(&self, _: &LanSpec) -> Result<()> {
        Ok(())
    }
    async fn apply_firewall(&self, _: &FirewallPlan) -> Result<()> {
        Err(NA)
    }
    async fn firewall_intact(&self) -> Result<bool> {
        Ok(false)
    }
    async fn clear_firewall(&self) -> Result<()> {
        Ok(())
    }
    async fn restore_stock_firewall(&self) -> Result<()> {
        Err(NA)
    }
    fn hold_awake(&self, _: &str) -> Result<AwakeToken> {
        Err(NA)
    }
    fn release_awake(&self, _: AwakeToken) -> Result<()> {
        Ok(())
    }
    fn ack_sleep(&self, _: SleepAckToken) -> Result<()> {
        Ok(())
    }
    async fn enable_lid_mode(&self, _: &LidModeSpec) -> Result<()> {
        Err(NA)
    }
    async fn disable_lid_mode(&self) -> Result<()> {
        Ok(())
    }
    async fn recover_from_crash(&self, _resume: bool) -> Result<RecoveryReport> {
        Ok(RecoveryReport::default())
    }
}
