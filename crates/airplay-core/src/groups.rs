//! Stereo identity comes from tight-sync metadata, never from names or IP proximity.
use crate::Device;
use std::collections::{BTreeSet, HashMap};

#[derive(Default)]
struct PairEvidence {
    homepod: bool,
    explicit: BTreeSet<String>,
    idle: BTreeSet<(String, String, String)>,
}

/// The idle HomePod pair form is UUID+1+UUID. Do not treat an ordinary gid,
/// a two-part gid, a shared room name or an Apple TV theater as a stereo pair.
fn idle_pair(device: &Device) -> Option<(String, String, String)> {
    if device.kind != crate::DeviceKind::HomePod
        || !device.id.to_ascii_lowercase().contains("._airplay._tcp.")
        || device.txt.get("psgtp").is_some_and(|v| v == "1")
    {
        return None;
    }
    let mut parts = device.group_id.as_deref()?.split('+');
    let first = uuid::Uuid::parse_str(parts.next()?).ok()?.to_string();
    if parts.next()? != "1" { return None; }
    let second = uuid::Uuid::parse_str(parts.next()?).ok()?.to_string();
    if parts.next().is_some() || first == second { return None; }
    let name = device.group_name.as_deref()?.trim();
    if name.is_empty() { return None; }
    Some((first, second, name.to_owned()))
}

/// Resolve membership from current advertisements across routes of each physical
/// receiver. Keep raw TXT untouched, and never cache inferred membership as raw
/// discovery data. The idle-form fallback requires two matching advertisements.
pub fn resolve_stereo_routes(mut devices: Vec<Device>) -> Vec<Device> {
    let mut evidence: HashMap<String, PairEvidence> = HashMap::new();
    for device in devices.iter().filter(|d| d.available && !d.manual) {
        let entry = evidence.entry(device.receiver_id()).or_default();
        entry.homepod |= device.kind == crate::DeviceKind::HomePod;
        if let Some(id) = &device.tight_sync_id {
            entry.explicit.insert(id.clone());
        }
        if let Some(idle) = idle_pair(device) {
            entry.idle.insert(idle);
        }
    }
    let mut resolved = HashMap::new();
    let mut candidates: HashMap<(String, String, String), Vec<String>> = HashMap::new();
    for (receiver, entry) in evidence.iter().filter(|(_, entry)| entry.homepod) {
        // Conflicting live routes must not invent a pair or pick an arbitrary ID.
        let explicit = if entry.explicit.len() == 1 { entry.explicit.first().cloned() } else { None };
        resolved.insert(receiver.clone(), explicit.clone());
        if entry.explicit.len() > 1 || entry.idle.len() != 1 { continue; }
        let idle = entry.idle.first().unwrap();
        if explicit.as_ref().is_some_and(|id| id != &idle.0) { continue; }
        candidates.entry(idle.clone()).or_default().push(receiver.clone());
    }
    // Multiple different idle records with the same leading ID are ambiguous.
    let mut candidate_counts = HashMap::new();
    for (id, _, _) in candidates.keys() {
        *candidate_counts.entry(id.clone()).or_insert(0usize) += 1;
    }
    for ((id, _, _), members) in candidates {
        if members.len() != 2 || candidate_counts.get(&id) != Some(&1) { continue; }
        // A third receiver claiming this ID, even on conflicting routes, is ambiguous.
        if evidence.iter().any(|(receiver, entry)| !members.contains(receiver)
            && (entry.explicit.contains(&id) || entry.idle.iter().any(|idle| idle.0 == id))) {
            continue;
        }
        for member in members { resolved.insert(member, Some(id.clone())); }
    }
    for device in &mut devices {
        if let Some(pair) = resolved.get(&device.receiver_id()) {
            device.tight_sync_id = pair.clone();
        }
    }
    devices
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
    for device in devices
        .iter()
        .filter(|d| d.kind == crate::DeviceKind::HomePod)
    {
        if let Some(id) = &device.tight_sync_id {
            let members = groups.entry(id.clone()).or_default();
            let old = members.get(&device.receiver_id());
            if old.is_none() || device.id.contains("._airplay._tcp.") {
                members.insert(device.receiver_id(), device.clone());
            }
        }
    }
    groups
        .into_iter()
        .map(|(id, members)| {
            let mut members = members.into_values().collect::<Vec<_>>();
            members.sort_by_key(|d| (!d.is_group_leader, d.receiver_id()));
            StereoPair {
                id: format!("stereo:{id}"),
                name: members
                    .iter()
                    .find_map(|d| d.group_name.clone())
                    .unwrap_or_else(|| "HomePod".into()),
                complete: members.len() == 2 && members.iter().all(|d| d.available),
                member_ids: members.into_iter().map(|d| d.id).collect(),
            }
        })
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    fn advertised(mac: &str, gid: &str, tsid: Option<&str>, kind: &str) -> Device {
        let mut txt = HashMap::from([
            ("deviceid".into(), mac.into()),
            ("model".into(), kind.into()),
            ("gid".into(), gid.into()),
            ("gpn".into(), "Example Stereo Pair".into()),
        ]);
        if let Some(tsid) = tsid { txt.insert("tsid".into(), tsid.into()); }
        Device::from_txt(format!("{mac}._airplay._tcp.local."), mac.into(),
            format!("{mac}.local."), vec![], 7000, txt)
    }

    const PAIR: &str = "11111111-1111-4111-8111-111111111111";
    const IDLE: &str = "11111111-1111-4111-8111-111111111111+1+22222222-2222-4222-8222-222222222222";

    #[test]
    fn idle_form_requires_two_distinct_matching_homepods() {
        let a = advertised("001122334455", IDLE, None, "AudioAccessory5,1");
        let b = advertised("001122334466", IDLE, None, "AudioAccessory5,1");
        assert!(stereo_pairs(&[a.clone()]).is_empty());
        assert!(stereo_pairs(&[a.clone(), a.clone()]).is_empty());
        let pairs = stereo_pairs(&[a.clone(), b.clone()]);
        assert_eq!(pairs.len(), 1);
        assert!(pairs[0].complete);
        assert_eq!(pairs[0].id, format!("stereo:{PAIR}"));
        let third = advertised("001122334477", IDLE, None, "AudioAccessory5,1");
        assert!(stereo_pairs(&[a.clone(), b.clone(), third]).is_empty());
        let mut theater = b.clone();
        theater.txt.insert("psgtp".into(), "1".into());
        assert!(stereo_pairs(&[a.clone(), theater]).is_empty());
        let other = advertised("001122334466", PAIR, None, "AudioAccessory5,1");
        assert!(stereo_pairs(&[a.clone(), other]).is_empty());
        let different_idle = "11111111-1111-4111-8111-111111111111+1+33333333-3333-4333-8333-333333333333";
        let conflict = advertised("001122334477", different_idle, None, "AudioAccessory5,1");
        assert!(stereo_pairs(&[a.clone(), b.clone(), conflict]).is_empty());
        let mut offline = b.clone();
        offline.available = false;
        assert!(stereo_pairs(&[a, offline]).is_empty());
    }

    #[test]
    fn explicit_pair_metadata_is_shared_across_live_routes_not_stale_ones() {
        let a = advertised("001122334455", "", Some(PAIR), "AudioAccessory5,1");
        let mut raop = a.clone();
        raop.id = "a._raop._tcp.local.".into();
        raop.tight_sync_id = None;
        let resolved = resolve_stereo_routes(vec![a.clone(), raop.clone()]);
        assert_eq!(resolved[1].tight_sync_id.as_deref(), Some(PAIR));
        let mut stale = a.clone();
        stale.available = false;
        assert!(resolve_stereo_routes(vec![stale, raop.clone()])[1].tight_sync_id.is_none());
        let mut conflict = raop;
        conflict.tight_sync_id = Some("different".into());
        assert!(resolve_stereo_routes(vec![a, conflict]).iter().all(|d| d.tight_sync_id.is_none()));
    }

    #[test]
    fn deduplicates_routes_and_does_not_mistake_a_multiroom_group_for_stereo() {
        let make = |id: &str, mac: &str, tight: Option<&str>| {
            let mut d = Device::from_txt(
                id.into(),
                "HomePod".into(),
                "speaker.local".into(),
                vec![],
                7000,
                HashMap::from([
                    ("model".into(), "AudioAccessory5,1".into()),
                    ("deviceid".into(), mac.into()),
                    ("gid".into(), "room-group".into()),
                ]),
            );
            d.tight_sync_id = tight.map(String::from);
            d
        };
        let a = make("a._airplay._tcp.local.", "001122334455", Some("pair"));
        let mut raop = a.clone();
        raop.id = "a._raop._tcp.local.".into();
        assert!(!stereo_pairs(&[a.clone(), raop.clone()])[0].complete);
        let b = make("b._airplay._tcp.local.", "001122334466", Some("pair"));
        assert!(stereo_pairs(&[a, raop, b])[0].complete);
        assert!(stereo_pairs(&[make("c", "001122334477", None)]).is_empty());
    }
}
