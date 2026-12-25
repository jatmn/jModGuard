//! What a launcher tells the application it starts.
//!
//! A revision-2 launcher sets `JMODGUARD_READY_FILE` and
//! `JMODGUARD_UPDATE_MAINTENANCE` and nothing that names its revision.
//! This release's launcher also sets `JMODGUARD_LAUNCHER_REVISION`.

use crate::db::REQUIRED_LAUNCHER_REVISION;

/// Claim the startup-notice batch once for this launcher lifetime. Old
/// launchers and standalone bots retain one batch per application process.
/// The marker is claimed before delivery: a crash during delivery must not
/// replay notices already sent to Discord.
pub fn claim_started_notice() -> std::io::Result<bool> {
    let Some(path) = std::env::var_os("JMODGUARD_STARTED_NOTICE_FILE") else {
        return Ok(true);
    };
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

/// Fatal Discord HTTP 401 at startup or gateway close 4004 uses this code.
/// Launchers at [`DISCORD_TOKEN_HOLD_LAUNCHER_REVISION`] or newer hold this child
/// with a long fallback retry (30 minutes, doubling to six hours). Under older
/// launchers application admission refuses startup. Fixing the token and restarting
/// resets the hold. Standalone bots still exit with this code. Keep distinct from
/// lost-lease/crash exit 1 and launcher handoff 77.
pub const DISCORD_TOKEN_REJECTED_EXIT_CODE: i32 = 78;

/// First launcher revision that holds fatal Discord authentication exits.
pub const DISCORD_TOKEN_HOLD_LAUNCHER_REVISION: u32 = 7;

/// Whether exiting on token rejection is safe from an old launcher's restart loop.
/// Pass [`detected_launcher_revision`]'s result; standalone processes may exit too.
pub fn launcher_holds_auth_exit(revision: Option<u32>) -> bool {
    revision.is_none_or(|revision| revision >= DISCORD_TOKEN_HOLD_LAUNCHER_REVISION)
}

/// `None` when this process was not started by a launcher.
/// A present value is the launcher revision to compare with
/// [`REQUIRED_LAUNCHER_REVISION`].
pub fn detected_launcher_revision() -> Option<u32> {
    refusal_revision(
        std::env::var("JMODGUARD_LAUNCHER_REVISION").ok(),
        std::env::var_os("JMODGUARD_READY_FILE").is_some()
            || std::env::var_os("JMODGUARD_UPDATE_MAINTENANCE").is_some(),
    )
}

/// Message to log when this process must idle. Health stays up; the process
/// must not exit, claim the writer lease, or moderate.
pub fn refusal_message() -> Option<String> {
    refusal_message_for(detected_launcher_revision())
}

fn refusal_message_for(revision: Option<u32>) -> Option<String> {
    let revision = revision?;
    if revision >= REQUIRED_LAUNCHER_REVISION {
        return None;
    }
    Some(format!(
        "this release requires launcher revision {REQUIRED_LAUNCHER_REVISION}; the running launcher is revision {revision}. Install a new image; the in-app updater cannot upgrade to it"
    ))
}

fn refusal_revision(revision: Option<String>, launcher_markers: bool) -> Option<u32> {
    if let Some(raw) = revision {
        return Some(raw.trim().parse::<u32>().unwrap_or(0));
    }
    launcher_markers.then_some(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_notice_is_claimed_once_across_child_restarts() {
        const CHILD: &str = "JMODGUARD_TEST_STARTED_NOTICE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            println!("startup-notice-claimed={}", claim_started_notice().unwrap());
            return;
        }
        let marker =
            std::env::temp_dir().join(format!("notice-test-{:032x}", rand::random::<u128>()));
        let child = |path: Option<&std::path::Path>| {
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            cmd.args([
                "--exact",
                "launcher_child::tests::startup_notice_is_claimed_once_across_child_restarts",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env_remove("JMODGUARD_STARTED_NOTICE_FILE");
            if let Some(path) = path {
                cmd.env("JMODGUARD_STARTED_NOTICE_FILE", path);
            }
            let result = cmd.output().unwrap();
            assert!(result.status.success(), "{result:?}");
            String::from_utf8(result.stdout)
                .unwrap()
                .contains("startup-notice-claimed=true")
        };
        assert!(child(Some(&marker)));
        for _ in 0..3 {
            assert!(!child(Some(&marker)));
        }
        // Standalone starts still announce; a new launcher gets a new marker.
        for _ in 0..2 {
            assert!(child(None));
        }
        let next = marker.with_extension("next");
        assert!(child(Some(&next)));
        std::fs::remove_file(marker).unwrap();
        std::fs::remove_file(next).unwrap();
    }
}
