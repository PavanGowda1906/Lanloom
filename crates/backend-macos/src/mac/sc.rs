//! SCDynamicStore: the uplink is a VPN-style dynamic service (`State:` keys only, never SCPreferences → no System
//! Settings clutter, O-R5) with `OverridePrimary`; configd then installs the default route and resolver (§2.4).

use core_foundation::array::CFArray;
use core_foundation::base::{CFType, TCFType};
use core_foundation::dictionary::CFDictionary;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use platform::UplinkSpec;
use system_configuration::dynamic_store::{SCDynamicStore, SCDynamicStoreBuilder};

pub const SERVICE_ID: &str = "dev.lanloom";
const IPV4: &str = "State:/Network/Service/dev.lanloom/IPv4";
const DNS: &str = "State:/Network/Service/dev.lanloom/DNS";

fn store() -> SCDynamicStore {
    SCDynamicStoreBuilder::new("lanloom").build()
}

fn s(v: &str) -> CFType {
    CFString::new(v).as_CFType()
}

fn arr(v: &[String]) -> CFType {
    let items: Vec<CFString> = v.iter().map(|x| CFString::new(x)).collect();
    CFArray::from_CFTypes(&items).as_CFType()
}

fn dict(pairs: Vec<(&str, CFType)>) -> CFDictionary {
    let pairs: Vec<(CFString, CFType)> = pairs.into_iter().map(|(k, v)| (CFString::new(k), v)).collect();
    CFDictionary::from_CFType_pairs(&pairs).to_untyped()
}

pub fn mask(prefix: u8) -> String {
    let m = if prefix == 0 { 0 } else { u32::MAX << (32 - u32::from(prefix.min(32))) };
    std::net::Ipv4Addr::from(m).to_string()
}

pub fn publish_uplink(spec: &UplinkSpec) -> bool {
    let mut ipv4 = vec![
        ("Addresses", arr(&[spec.addr.to_string()])),
        ("SubnetMasks", arr(&[mask(spec.prefix)])),
        ("Router", s(&spec.gateway.to_string())),
        ("InterfaceName", s(&spec.ifname)),
    ];
    if spec.make_primary {
        ipv4.push(("OverridePrimary", CFNumber::from(1i32).as_CFType()));
    }
    let dns: Vec<String> = spec.dns.iter().map(ToString::to_string).collect();
    let st = store();
    st.set(IPV4, dict(ipv4)) && st.set(DNS, dict(vec![("ServerAddresses", arr(&dns))]))
}

pub fn withdraw_uplink() -> bool {
    let st = store();
    let a = st.remove(IPV4);
    let b = st.remove(DNS);
    a || b
}

pub fn uplink_present() -> bool {
    store().get(IPV4).is_some()
}

/// (PrimaryService, PrimaryInterface) from `State:/Network/Global/IPv4`.
pub fn primary() -> Option<(String, String)> {
    let v = store().get("State:/Network/Global/IPv4")?;
    let d = v.downcast_into::<CFDictionary>()?;
    let get = |k: &str| -> Option<String> {
        let key = CFString::new(k);
        let p = d.find(key.as_concrete_TypeRef().cast())?;
        // SAFETY: values under these keys are CFStrings per the SystemConfiguration schema; checked via type id.
        let t = unsafe { CFType::wrap_under_get_rule(*p) };
        t.downcast::<CFString>().map(|s| s.to_string())
    };
    Some((get("PrimaryService")?, get("PrimaryInterface")?))
}

/// A full-tunnel VPN owns the primary route (T-R11) — not us.
pub fn vpn_primary(service: &str, iface: &str) -> bool {
    service != SERVICE_ID && ["utun", "ipsec", "ppp", "tun"].iter().any(|p| iface.starts_with(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        assert_eq!(mask(24), "255.255.255.0");
        assert!(vpn_primary("A1B2-TAILSCALE", "utun4"));
        assert!(!vpn_primary(SERVICE_ID, "feth0"));
        assert!(!vpn_primary("WIFI-UUID", "en0"));
    }
}
