//! Explicit tight-sync identity and deliberately unconfirmed HomePod group candidates.
//! A shared gid (even UUID+UUID) can describe temporary multiroom, not stereo.
use crate::{Device, DeviceKind};
use std::collections::{BTreeSet, HashMap};

#[derive(Default)]
struct PairEvidence {
    homepod: bool,
    explicit: BTreeSet<String>,
    conflicting: bool,
}

fn airplay(device: &Device) -> bool {
    device.id.to_ascii_lowercase().contains("._airplay._tcp.")
}

fn live(device: &Device) -> bool {
    device.available && !device.manual
}

/// Native stereo needs a known physical receiver and an AirPlay 2 route,
/// not just an advertised group name or a RAOP-only record.
pub fn usable_stereo_route(device: &Device) -> bool {
    live(device) && airplay(device) && device.kind == DeviceKind::HomePod
        && device.supports_airplay2 && device.hardware_id.is_some()
        && !device.addresses.is_empty() && device.port != 0
}

/// Normalize explicit IDs across live routes only. Conflicts and groups with
/// more than two physical members must not be presented as native pairs.
pub fn resolve_stereo_routes(mut devices: Vec<Device>) -> Vec<Device> {
    let mut evidence: HashMap<String, PairEvidence> = HashMap::new();
    for device in devices.iter().filter(|d| live(d)) {
        let entry = evidence.entry(device.receiver_id()).or_default();
        entry.homepod |= device.kind == DeviceKind::HomePod;
        for marker in [crate::group_info::CONFLICT,crate::group_info::TXT_CONFLICT] {
            if let Some(claims) = device.txt.get(marker) {
                entry.conflicting = true;
                entry.explicit.extend(claims.split(',').filter_map(valid_uuid));
            }
        }
        for claim in [device.txt.get("tsid"),device.tight_sync_id.as_ref()].into_iter().flatten() {
            if let Some(id) = valid_uuid(claim) {
                entry.explicit.insert(id);
            } else if !claim.starts_with("local:") || device.txt.get("tsid") == Some(claim) {
                entry.conflicting = true;
            }
        }
    }
    let mut claims: HashMap<String, usize> = HashMap::new();
    for entry in evidence.values() {
        for id in &entry.explicit {
            *claims.entry(id.clone()).or_default() += 1;
        }
    }
    for device in &mut devices {
        if device.kind == DeviceKind::HomePod || evidence.get(&device.receiver_id()).is_some_and(|e| e.homepod) {
            device.tight_sync_id = if live(device) {
                evidence.get(&device.receiver_id()).and_then(|e| {
                    let id = e.explicit.first()?;
                    (e.homepod && !e.conflicting && e.explicit.len() == 1 && claims.get(id).copied().unwrap_or(0) <= 2)
                        .then(|| id.clone())
                })
            } else {
                None
            };
        }
    }
    devices
}

/// The complete compound group ID matters for current membership. The first
/// component is also used to scope local confirmation; the second may rotate.
fn valid_uuid(value: &str) -> Option<String> {
    uuid::Uuid::parse_str(value.trim()).ok().filter(|id| !id.is_nil()).map(|id| id.to_string())
}

fn compound_gid(value: &str) -> Option<(String, String)> {
    let parts: Vec<_> = value.split('+').collect();
    let (a, b, marker) = match parts.as_slice() {
        [a,b] => (*a,*b,""),
        [a,"1",b] => (*a,*b,"+1"),
        _ => return None,
    };
    let a = valid_uuid(a)?;
    let b = valid_uuid(b)?;
    if a == b { return None; }
    Some((a.clone(), format!("{a}{marker}+{b}")))
}

#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct StereoCandidate {
    pub id: String,
    /// Physical receiver identities, leader first. Never DNS service names.
    pub member_ids: Vec<String>,
}

/// Recover the exact physical identities from a previously confirmed local ID.
/// This is display-only information; it cannot establish live membership.
pub fn confirmed_candidate_from_id(id: &str) -> Option<StereoCandidate> {
    let parts: Vec<_> = id.split(':').collect();
    let ["local", first, second, root] = parts.as_slice() else { return None; };
    let a = crate::discovery::normalize_hardware_id(first)?;
    let b = crate::discovery::normalize_hardware_id(second)?;
    let root = valid_uuid(root)?;
    if a >= b || id != format!("local:{a}:{b}:{root}") { return None; }
    Some(StereoCandidate {
        id: id.into(),
        member_ids: vec![format!("hardware:{a}"), format!("hardware:{b}")],
    })
}

fn group_route(device: &Device) -> bool {
    live(device) && airplay(device)
}

fn flag(device: &Device, name: &str) -> bool {
    device.txt.get(name).is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

fn usable_candidate_observation(device: &Device) -> bool {
    !device.txt.contains_key(crate::group_info::UNAVAILABLE)
        && !device.txt.contains_key(crate::group_info::CONFLICT)
        && !device.txt.contains_key(crate::group_info::TXT_CONFLICT)
        // Malformed explicit stereo evidence is a conflict, not a license
        // to infer a different pair from the group fields.
        && !device.txt.contains_key("tsid")
}

fn theater(device: &Device) -> bool {
    flag(device, "psgtp") || ["psgid", "pgmid", "pgms"].iter()
        .any(|k| device.txt.get(*k).is_some_and(|v| !v.is_empty() && v != "0"))
}

/// A plausible two-member group is not sufficient proof of native stereo.
/// This is only a candidate, even with reciprocal parent/leader evidence.
/// Reject ambiguous routes, theater groups, duplicates and a third member.
pub fn stereo_candidates(devices: &[Device]) -> Vec<StereoCandidate> {
    let mut physical: HashMap<String, Vec<&Device>> = HashMap::new();
    for d in devices.iter().filter(|d| group_route(d)) {
        physical.entry(d.receiver_id()).or_default().push(d);
    }
    let mut result = Vec::new();
    for routes in physical.values() {
        let [leader] = routes.as_slice() else { continue; };
        if !usable_candidate_observation(leader) || !usable_stereo_route(leader)
            || !leader.is_group_leader
            || !flag(leader, "gcgl") || theater(leader)
            || leader.txt.contains_key("pgid") || leader.tight_sync_id.is_some()
            || leader.addresses.is_empty() { continue; }
        let Some((root, gid)) = leader.group_id.as_deref().and_then(compound_gid) else { continue; };
        // A third route may advertise only the leading UUID or a different
        // suffix while transitioning. Do not ignore that ambiguous claim.
        // A recognizable leading UUID is sufficient to block an ambiguous
        // third claim, even when its suffix is malformed. Accepting a member
        // still requires a fully valid and matching compound ID below.
        let claims_root = |value: &str| value.split('+').next()
            .and_then(valid_uuid).is_some_and(|r| r == root);
        let device_claims_root = |d: &Device| d.group_id.as_deref().is_some_and(claims_root)
            || d.txt.get("pgid").is_some_and(|v| claims_root(v))
            || d.txt.get(crate::group_info::GROUP_ROOT_CONFLICT)
                .is_some_and(|roots| roots.split(',').any(|r| r == root));
        let matching: Vec<_> = physical.iter().filter(|(_, paths)| paths.iter().any(|d|
            device_claims_root(d)
        )).collect();
        if matching.len() != 2 { continue; }
        let leader_id = leader.receiver_id();
        let Some((_, paths)) = matching.into_iter().find(|(id, _)| id.as_str() != leader_id.as_str()) else { continue; };
        let [member] = paths.as_slice() else { continue; };
        if !usable_candidate_observation(member) || !usable_stereo_route(member)
            || member.model.is_none() || member.model != leader.model
            || (member.port == leader.port && member.addresses.iter().any(|ip| leader.addresses.contains(ip)))
            || member.is_group_leader || !flag(member, "gcgl") || !flag(member, "pgcgl")
            || theater(member) || member.tight_sync_id.is_some() || member.addresses.is_empty()
            || member.group_id.as_deref().and_then(compound_gid).map_or(true, |(_, g)| g != gid)
            || member.txt.get("pgid").and_then(|v| compound_gid(v)).map_or(true, |(_, g)| g != gid)
        { continue; }
        let member_id = member.receiver_id();
        if devices.iter().any(|d| live(d) && d.receiver_id() != leader_id
            && d.receiver_id() != member_id
            && (device_claims_root(d) || d.txt.get(crate::group_info::RAW_GROUP_ROOTS)
                .is_some_and(|roots| roots.split(',').any(|r| r == root)))) {
            continue;
        }
        // Another live route with explicit stereo metadata takes precedence.
        if devices.iter().any(|d| live(d)
            && (d.receiver_id() == leader_id || d.receiver_id() == member_id)
            && (d.tight_sync_id.is_some() || !usable_candidate_observation(d))) { continue; }
        let mut macs = [leader.hardware_id.as_deref().unwrap(), member.hardware_id.as_deref().unwrap()];
        macs.sort_unstable();
        result.push(StereoCandidate {
            id: format!("local:{}:{}:{root}", macs[0], macs[1]),
            member_ids: vec![leader_id, member_id],
        });
    }
    result.sort_by(|a,b| a.id.cmp(&b.id));
    result
}

/// A locally confirmed group is revalidated against live observations each
/// time. It is not a protocol-derived tight-sync ID and is never written to TXT.
pub fn apply_confirmed_candidates(devices: &mut [Device], candidates: &[StereoCandidate],
    is_confirmed: impl Fn(&str) -> bool)
{
    for candidate in candidates.iter().filter(|c| is_confirmed(&c.id)) {
        for d in devices.iter_mut().filter(|d| live(d)) {
            if candidate.member_ids.contains(&d.receiver_id()) && d.tight_sync_id.is_none() {
                d.tight_sync_id = Some(candidate.id.clone());
            }
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct StereoPair {
    pub id: String,
    pub name: String,
    pub member_ids: Vec<String>,
    pub complete: bool,
}

pub fn stereo_pairs(devices: &[Device]) -> Vec<StereoPair> {
    let devices = resolve_stereo_routes(devices.to_vec());
    let mut groups: HashMap<String, HashMap<String, Device>> = HashMap::new();
    for device in devices.iter().filter(|d| d.kind == DeviceKind::HomePod && live(d)) {
        if let Some(id) = &device.tight_sync_id {
            let members = groups.entry(id.clone()).or_default();
            let old = members.get(&device.receiver_id());
            if old.is_none() || (usable_stereo_route(device) && !old.is_some_and(usable_stereo_route))
                || (airplay(device) && !old.is_some_and(airplay)) {
                members.insert(device.receiver_id(), device.clone());
            }
        }
    }
    let mut result: Vec<_> = groups.into_iter().map(|(id, members)| {
        let mut members = members.into_values().collect::<Vec<_>>();
        members.sort_by_key(|d| (!d.is_group_leader, d.receiver_id()));
        StereoPair {
            id: format!("stereo:{id}"),
            name: members.iter().find_map(|d| d.group_name.clone()).unwrap_or_else(|| "HomePod".into()),
            complete: members.len() == 2 && members.iter().all(usable_stereo_route)
                && !(members[0].port == members[1].port
                    && members[0].addresses.iter().any(|ip| members[1].addresses.contains(ip))),
            member_ids: members.into_iter().map(|d| d.id).collect(),
        }
    }).collect();
    result.sort_by(|a,b| a.id.cmp(&b.id));
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    const ROOT: &str = "11111111-1111-4111-8111-111111111111";
    const GID: &str = "11111111-1111-4111-8111-111111111111+22222222-2222-4222-8222-222222222222";
    const ROTATED: &str = "11111111-1111-4111-8111-111111111111+33333333-3333-4333-8333-333333333333";
    fn speaker(mac: &str, gid: &str, leader: bool) -> Device {
        let mut txt = HashMap::from([
            ("deviceid".into(), mac.into()),
            ("model".into(), "AudioAccessory5,1".into()),
            ("gid".into(), gid.into()),
            ("features".into(), "0x4A7FCA00,0x3C356BD0".into()),
            ("igl".into(), if leader {"1"} else {"0"}.into()),
            ("gcgl".into(), "1".into()),
        ]);
        if !leader {
            txt.insert("pgid".into(), gid.into());
            txt.insert("pgcgl".into(), "1".into());
        }
        let mut d = Device::from_txt(format!("{mac}._airplay._tcp.local."), "Example speaker".into(),
            format!("{mac}.local."), vec![std::net::IpAddr::V4(std::net::Ipv4Addr::new(192,0,2,
                u8::from_str_radix(&mac[10..],16).unwrap()))], 7000, txt);
        d.supports_airplay2 = true;
        d
    }
    fn members(gid: &str) -> Vec<Device> {
        vec![speaker("001122334455",gid,true),speaker("001122334466",gid,false)]
    }
    #[test]
    fn ordinary_group_requires_confirmation_and_rotation_preserves_candidate_identity() {
        let mut d = members(GID);
        assert!(stereo_pairs(&d).is_empty());
        let c = stereo_candidates(&d);
        assert_eq!(c.len(),1);
        assert_eq!(c[0].member_ids.len(),2);
        assert_eq!(c[0].id, stereo_candidates(&members(ROTATED))[0].id);
        apply_confirmed_candidates(&mut d,&c, |_| false);
        assert!(d.iter().all(|d| d.tight_sync_id.is_none()));
        apply_confirmed_candidates(&mut d,&c, |_| true);
        assert!(d.iter().all(|d| d.tight_sync_id.as_deref()==Some(c[0].id.as_str())));
        // Never mutate advertisements or accept synthetic IDs as protocol evidence.
        assert!(d.iter().all(|d| !d.txt.contains_key("tsid")));
        assert!(resolve_stereo_routes(d).iter().all(|d| d.tight_sync_id.is_none()));
    }
    #[test]
    fn rejects_split_single_uuid_theater_third_member_missing_parent_and_offline() {
        let mut d = members(GID);
        d[1].group_id = Some(ROTATED.into());
        assert!(stereo_candidates(&d).is_empty());
        assert!(stereo_candidates(&members(ROOT)).is_empty());
        let mut d = members(GID);
        d.push(speaker("001122334477",GID,false));
        assert!(stereo_candidates(&d).is_empty());
        let mut d=members(GID);
        d.push(speaker("001122334477",ROOT,false));
        assert!(stereo_candidates(&d).is_empty());
        let mut d=members(GID);
        d.push(speaker("001122334477",ROTATED,false));
        assert!(stereo_candidates(&d).is_empty());
        let mut d = members(GID);
        d[1].txt.insert("psgtp".into(),"1".into());
        assert!(stereo_candidates(&d).is_empty());
        let mut d = members(GID);
        d[1].txt.remove("pgid");
        assert!(stereo_candidates(&d).is_empty());
        let mut d = members(GID);
        d[1].available=false;
        assert!(stereo_candidates(&d).is_empty());
        let mut d = members(GID);
        d[1].is_group_leader=true;
        assert!(stereo_candidates(&d).is_empty());
        let mut d = members(GID);
        d[1].addresses=d[0].addresses.clone();
        assert!(stereo_candidates(&d).is_empty());
        let mut d = members(GID);
        d[1].model=Some("AudioAccessory6,1".into());
        assert!(stereo_candidates(&d).is_empty());
        let mut d = members(GID);
        d[1].hardware_id=None;
        assert!(stereo_candidates(&d).is_empty());
        let mut d = members(GID);
        let mut duplicate=d[1].clone(); duplicate.id="other._airplay._tcp.local.".into();
        d.push(duplicate);
        assert!(stereo_candidates(&d).is_empty());
    }
    #[test]
    fn malformed_third_group_claim_blocks_local_pair() {
        for claim in [format!("{ROOT}+malformed"), format!(" {ROOT} +1+"), format!("{ROOT}+{ROOT}")] {
            let mut d = members(GID);
            d.push(speaker("001122334477", &claim, false));
            assert!(stereo_candidates(&d).is_empty(), "accepted {claim}");
            let mut d = members(GID);
            let mut third = speaker("001122334477", "unrelated", true);
            third.txt.insert("pgid".into(), claim);
            d.push(third);
            assert!(stereo_candidates(&d).is_empty());
        }
    }

    #[test]
    fn contradictory_third_group_claims_survive_normalization_and_block_candidates() {
        for (lower, upper) in [("gid", "GID"), ("pgid", "PGID")] {
            for service in ["_airplay", "_raop"] {
                let mut d = members(GID);
                let mut txt = HashMap::from([
                    ("deviceid".into(), "001122334477".into()),
                    ("model".into(), "AudioAccessory5,1".into()),
                    (lower.into(), "unrelated".into()),
                    (upper.into(), GID.into()),
                ]);
                // Internal evidence markers must never be accepted from the wire.
                txt.insert(crate::group_info::GROUP_ROOT_CONFLICT.into(), "forged".into());
                let mut third = Device::from_txt(format!("third.{service}._tcp.local."),
                    "Third".into(), "third.local.".into(), vec!["192.0.2.77".parse().unwrap()], 7000, txt);
                assert_eq!(third.txt.get(crate::group_info::GROUP_ROOT_CONFLICT).map(String::as_str), Some(ROOT));
                assert_eq!(third.txt.get(lower).map(String::as_str), Some("unrelated"));
                d.push(third.clone());
                assert!(stereo_candidates(&d).is_empty());
                third.available = false;
                d[2] = third;
                assert_eq!(stereo_candidates(&d).len(), 1);
            }
        }
    }

    #[test]
    fn superseded_raw_group_root_blocks_only_third_receiver() {
        let mut d = members(GID);
        // Old roots on the selected two devices are not positive membership
        // evidence and do not prevent using their matching fresh observation.
        d[0].txt.insert(crate::group_info::RAW_GROUP_ROOTS.into(), ROOT.into());
        assert_eq!(stereo_candidates(&d).len(), 1);
        let mut third = speaker("001122334477", "unrelated", true);
        third.txt.insert(crate::group_info::RAW_GROUP_ROOTS.into(), ROOT.into());
        d.push(third);
        assert!(stereo_candidates(&d).is_empty());
        d[2].available = false;
        assert_eq!(stereo_candidates(&d).len(), 1);
    }

    #[test]
    fn missing_observations_cannot_create_pairs_or_hide_third_member_claims() {
        let mut d=members(GID);
        d[1].txt.insert(crate::group_info::UNAVAILABLE.into(),"1".into());
        assert!(stereo_candidates(&d).is_empty());
        let mut d=members(GID);
        let mut third=speaker("001122334477",GID,false);
        third.txt.insert(crate::group_info::UNAVAILABLE.into(),"1".into());
        d.push(third);
        assert!(stereo_candidates(&d).is_empty());
    }
    #[test]
    fn explicit_ids_win_and_are_deduplicated_across_live_routes() {
        let mut d=members(GID);
        d[0].tight_sync_id=Some(ROOT.into());
        d[1].tight_sync_id=Some(ROOT.into());
        let mut raop=d[0].clone(); raop.id="a._raop._tcp.local.".into(); raop.tight_sync_id=None;
        d.push(raop);
        assert_eq!(stereo_pairs(&d).len(),1);
        assert!(stereo_pairs(&d)[0].complete);
        assert!(stereo_candidates(&d).is_empty());
        assert_eq!(resolve_stereo_routes(d.clone())[2].tight_sync_id.as_deref(),Some(ROOT));
        d[0].available=false;
        assert!(resolve_stereo_routes(d.clone())[2].tight_sync_id.is_none());
        d[0].available=true;
        d[2].tight_sync_id=Some("different".into());
        let resolved=resolve_stereo_routes(d);
        assert!(resolved[0].tight_sync_id.is_none() && resolved[2].tight_sync_id.is_none());
    }
    #[test]
    fn conflicting_direct_and_mdns_ids_do_not_form_a_pair_on_alternate_routes() {
        let mut d=members(GID);
        d[0].tight_sync_id=Some(ROOT.into());
        d[1].tight_sync_id=Some(ROOT.into());
        d[0].txt.insert(crate::group_info::CONFLICT.into(),"different".into());
        let mut raop=d[0].clone();
        raop.id="a._raop._tcp.local.".into();
        raop.txt.remove(crate::group_info::CONFLICT);
        d.push(raop);
        let resolved=resolve_stereo_routes(d);
        assert!(resolved[0].tight_sync_id.is_none());
        assert!(resolved[2].tight_sync_id.is_none());
        assert!(!stereo_pairs(&resolved).iter().any(|p| p.complete));
    }
    #[test]
    fn alternate_route_with_malformed_tsid_blocks_explicit_and_local_grouping() {
        let mut d=members(GID);
        let mut raop=d[0].clone();
        raop.id="a._raop._tcp.local.".into();
        raop.txt.insert("tsid".into(),"malformed".into());
        d.push(raop);
        assert!(stereo_candidates(&d).is_empty());
        d[0].tight_sync_id=Some(ROOT.into());
        d[1].tight_sync_id=Some(ROOT.into());
        assert!(!stereo_pairs(&d).iter().any(|p| p.complete));
    }
    #[test]
    fn repeated_resolution_retains_conflicting_raw_claims() {
        let mut d=members(GID);
        d[0].txt.insert("tsid".into(),ROOT.into());
        d[0].tight_sync_id=Some(ROOT.into());
        d[0].txt.insert(crate::group_info::CONFLICT.into(),
            "22222222-2222-4222-8222-222222222222".into());
        d[1].txt.insert("tsid".into(),ROOT.into());
        d[1].tight_sync_id=Some(ROOT.into());
        let resolved=resolve_stereo_routes(d);
        assert!(resolved[0].tight_sync_id.is_none());
        assert!(!stereo_pairs(&resolved).iter().any(|p| p.complete));
    }
    #[test]
    fn malformed_explicit_ids_never_promote_a_group() {
        let mut d=members(GID);
        for member in &mut d {
            member.tight_sync_id=Some("not-a-uuid".into());
        }
        assert!(stereo_pairs(&d).is_empty());
        for member in &mut d {
            member.tight_sync_id=None;
            member.txt.insert("tsid".into(),"not-a-uuid".into());
        }
        assert!(stereo_candidates(&d).is_empty());
    }
    #[test]
    fn explicit_pairs_need_usable_airplay_routes_and_distinct_endpoints() {
        let mut d=members(GID);
        for device in &mut d { device.tight_sync_id=Some(ROOT.into()); }
        assert!(stereo_pairs(&d)[0].complete);
        d[1].supports_airplay2=false;
        assert!(!stereo_pairs(&d)[0].complete);
        d[1].supports_airplay2=true;
        d[1].addresses=d[0].addresses.clone();
        assert!(!stereo_pairs(&d)[0].complete);
        d[1].addresses=vec!["192.0.2.2".parse().unwrap()];
        d[1].hardware_id=None;
        assert!(!stereo_pairs(&d)[0].complete);
    }
    #[test]
    fn explicit_group_with_three_receivers_is_not_a_stereo_pair() {
        let mut d=members(GID);
        d.push(speaker("001122334477",GID,false));
        for member in &mut d { member.tight_sync_id=Some(ROOT.into()); }
        assert!(stereo_pairs(&d).is_empty());
    }
}
