//! Launcher advice tests for [`launcher_status`](super::launcher_status).
use jmodguard::db::{
    ComponentObservation, ComponentRelease, ComponentUpdate, LauncherCompatibility,
    UPDATE_CONTROL_PROTOCOL, UpgradeCompatibility,
};

fn launcher_advice(running: u32, available: u32, minimum: u32) -> serde_json::Value {
    let now = 1_700_000_000;
    let guild = jmodguard::db::guild_data::SCHEMA_VERSION;
    let candidate = ComponentRelease {
        component: "bot".into(),
        channel: "latest".into(),
        release_id: "fixture".into(),
        source_sha: "c".repeat(40),
        published_at: "2026-10-01T00:00:00Z".into(),
        image: "ghcr.io/jatmn/jmodguard-bot".into(),
        digest: format!("sha256:{}", "a".repeat(64)),
        min_schema: 15,
        max_schema: 15,
        result_schema: 15,
        min_api: 1,
        max_api: 1,
        launcher_protocol: 1,
        launcher: Some(LauncherCompatibility {
            revision: available,
            min_revision: minimum,
        }),
        base_abi: "debian-bookworm-amd64".into(),
        upgrade: Some(UpgradeCompatibility {
            control_protocol: UPDATE_CONTROL_PROTOCOL,
            min_core: 15,
            min_guild: 1,
            guild_schema: guild,
        }),
    };
    let row = ComponentUpdate {
        component: "bot".into(),
        channel: "latest".into(),
        cadence: "off".into(),
        candidate: Some(candidate),
        checked_at: Some(now),
        check_error: None,
        desired: None,
        desired_launcher: None,
        installed: None,
        installed_launcher: None,
        launcher_sha256: None,
        launcher_installed_at: None,
        previous: None,
        observed: Some(ComponentObservation {
            source_sha: "d".repeat(40),
            executable_sha256: "e".repeat(64),
            admin_sha256: None,
            base_image_sha: "d".repeat(40),
            started_at: now,
            min_schema: 15,
            max_schema: 15,
            api_capability: 1,
            self_update_enabled: true,
            base_abi: "debian-bookworm-amd64".into(),
            guild_schema: Some(guild),
            update_protocol: UPDATE_CONTROL_PROTOCOL,
            launcher_revision: running,
            baked_launcher_revision: running,
        }),
        observed_at: Some(now),
        installed_at: None,
        state: "idle".into(),
        last_error: None,
    };
    super::launcher_status(&row, now)
}

#[test]
fn required_verifier_launcher_is_blocked_before_the_verifier_era() {
    let verifier = jmodguard::db::VERIFIER_LAUNCHER_REVISION;
    for minimum in [verifier, verifier + 1] {
        let advice = launcher_advice(verifier - 1, minimum, minimum);
        assert_eq!(advice["state"], "blocked");
        assert_eq!(advice["installable"], false);
        assert_eq!(advice["running"], verifier - 1);
        assert_eq!(advice["minimum"], minimum);
        assert_eq!(advice["available"], minimum);
        assert_eq!(
            advice["reason"],
            jmodguard::db::PRE_VERIFIER_LAUNCHER_HOP_REFUSED
        );
    }
    let advice = launcher_advice(verifier, verifier + 1, verifier + 1);
    assert_eq!(advice["state"], "required_first");
    assert_eq!(advice["installable"], false);
}
