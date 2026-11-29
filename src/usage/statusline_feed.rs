//! The status-line feed: usage read off Claude Code's own status line.
//!
//! After each reply, Claude Code hands its `statusLine` command a JSON object
//! on stdin whose `rate_limits` holds the 5h and 7d windows of the account
//! that served the reply (`used_percentage` 0-100, `resets_at` epoch seconds).
//! Measured 2026-11-28 on Claude Code 2.1.332, Team plan: absent before the
//! session's first reply, present on every run after it. The status-line
//! script pipes that object to `clauth statusline-feed` ([`run`]), which saves
//! it at `~/.clauth/statusline/<session id>.json`.
//!
//! The scheduler reads it ([`newest_matching`]) only where it would otherwise
//! send its header probe: the active account, `/usage` refusing. A feed
//! reading costs no request, so it opens no window and reads an account whose
//! last `/usage` body said 0%, which the probe may not touch (#110).
//!
//! A reading names no account. It is matched to one by its 7d reset, which
//! differs per account by hours: within [`MATCH_TOLERANCE_SECS`] of the
//! account's stored 7d reset, and of no other account's. A session that
//! followed a switch therefore never lands its reading on the wrong account.
//! A session on its own login (a `clauth start` runtime, named by its
//! `CLAUDE_CONFIG_DIR`, or a token in its environment) may run on any
//! account, so it saves nothing ([`saves_for`]): only sessions on the global
//! login, which the active account is, feed the scheduler.

use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The stdin ceiling: the status-line object is a few KB.
const MAX_PAYLOAD_BYTES: u64 = 256 * 1024;

/// How old a saved reading may be and still stand in for a `/usage` poll. The
/// status line runs on replies, so a busy account refreshes it constantly; an
/// older one means the sessions went quiet and the probe path takes over.
pub(crate) const FEED_MAX_AGE_SECS: i64 = 300;

/// How far a reading's 7d reset may sit from an account's stored one and still
/// be that account's. Accounts' weekly resets differ by hours; the status line
/// and `/usage` differed by 0.4 s for the same account (2026-11-28).
pub(crate) const MATCH_TOLERANCE_SECS: i64 = 60;

/// Saved readings older than this are removed on a scan: one file per session,
/// and sessions end.
const REAP_AFTER_SECS: i64 = 86_400;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) struct FeedWindow {
    pub(crate) used_percentage: f64,
    pub(crate) resets_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) struct FeedReading {
    pub(crate) observed_at: i64,
    pub(crate) five_hour: FeedWindow,
    pub(crate) seven_day: FeedWindow,
}

/// The session id and reading in one status-line object. `None` without both
/// windows, with a value out of range, or with a session id that is not a
/// plain file name.
pub(crate) fn parse_payload(input: &str, now: i64) -> Option<(String, FeedReading)> {
    let v: serde_json::Value = serde_json::from_str(input).ok()?;
    let sid = v.get("session_id")?.as_str()?;
    if sid.is_empty()
        || sid.len() > 128
        || !sid
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return None;
    }
    let limits = v.get("rate_limits")?;
    let window = |key: &str| -> Option<FeedWindow> {
        let w = limits.get(key)?;
        let used = w.get("used_percentage")?.as_f64()?;
        let resets_at = w.get("resets_at")?.as_i64()?;
        ((0.0..=100.0).contains(&used) && resets_at > 0).then_some(FeedWindow {
            used_percentage: used,
            resets_at,
        })
    };
    Some((
        sid.to_string(),
        FeedReading {
            observed_at: now,
            five_hour: window("five_hour")?,
            seven_day: window("seven_day")?,
        },
    ))
}

/// Whether a status line run under `config_dir` (its `CLAUDE_CONFIG_DIR`)
/// may save: only a session on the global login at `global`, with no login
/// of its own in the environment (`own_login`, [`OWN_LOGIN_ENVS`]).
fn saves_for(config_dir: Option<&std::ffi::OsStr>, global: &Path, own_login: bool) -> bool {
    !own_login && config_dir.is_none_or(|d| d.is_empty() || Path::new(d) == global)
}

/// Credential overrides and handoffs that can bypass the global login.
const OWN_LOGIN_ENVS: [&str; 8] = [
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "ANTHROPIC_API_KEY",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_SECURESTORAGE_CONFIG_DIR",
    "CLAUDE_CODE_GATEWAY_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_BG_AUTH_SNAPSHOT_PATH",
];

/// Claude Code passes `CLAUDE_PID` to the status line, but may consume or
/// scrub credentials and their markers before spawning it. Check the launch
/// environment too when the session identifies its process.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn session_may_use_own_login() -> bool {
    let Some(pid) = std::env::var_os("CLAUDE_PID") else {
        return false;
    };
    pid.to_str()
        .and_then(|pid| pid.parse::<u32>().ok())
        .and_then(crate::runtime::process_environ)
        .is_none_or(|env| {
            OWN_LOGIN_ENVS
                .iter()
                .any(|key| crate::runtime::environ_sets(&env, key))
        })
}

pub(crate) fn feed_dir() -> Option<PathBuf> {
    crate::profile::clauth_dir()
        .ok()
        .map(|d| d.join("statusline"))
}

/// Save `input`'s reading under `dir`. Silent: a status line has no use for an
/// error, and a missed reading is replaced by the next reply's.
pub(crate) fn save_in(dir: &Path, input: &str, now: i64) -> Option<PathBuf> {
    let (sid, reading) = parse_payload(input, now)?;
    std::fs::create_dir_all(dir).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    let path = dir.join(format!("{sid}.json"));
    let body = serde_json::to_vec(&reading).ok()?;
    crate::profile::atomic_write_600(&path, body).ok()?;
    Some(path)
}

/// `clauth statusline-feed`: read the status-line object on stdin and save its
/// reading. Prints nothing and always succeeds.
pub(crate) fn run() -> anyhow::Result<()> {
    let mut input = String::new();
    let _ = std::io::stdin()
        .take(MAX_PAYLOAD_BYTES)
        .read_to_string(&mut input);
    let global = crate::profile::claude_dir().ok();
    let config_dir = std::env::var_os("CLAUDE_CONFIG_DIR");
    let own_login = OWN_LOGIN_ENVS
        .iter()
        .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()));
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let own_login = own_login || session_may_use_own_login();
    if global.is_some_and(|g| saves_for(config_dir.as_deref(), &g, own_login))
        && let Some(dir) = feed_dir()
    {
        let _ = save_in(&dir, &input, crate::usage::now_epoch_secs());
    }
    Ok(())
}

/// The newest reading under `dir` that belongs to the account whose stored 7d
/// reset is `seven_day_reset`: observed within [`FEED_MAX_AGE_SECS`] and not
/// ahead of `now`, both windows still open, its 7d reset within
/// [`MATCH_TOLERANCE_SECS`] of `seven_day_reset` and of none of `others` (the
/// other accounts' stored 7d resets). Removes readings older than a day.
pub(crate) fn newest_matching(
    dir: &Path,
    seven_day_reset: i64,
    others: &[i64],
    now: i64,
) -> Option<FeedReading> {
    let near = |a: i64, b: i64| (a - b).abs() <= MATCH_TOLERANCE_SECS;
    let mut best: Option<FeedReading> = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let reading = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<FeedReading>(&b).ok());
        let Some(r) = reading else {
            let old = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age.as_secs() as i64 > REAP_AFTER_SECS);
            if old {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        };
        if now - r.observed_at > REAP_AFTER_SECS {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        if now - r.observed_at > FEED_MAX_AGE_SECS
            || r.observed_at > now
            || r.five_hour.resets_at <= now
            || r.seven_day.resets_at <= now
            || !near(r.seven_day.resets_at, seven_day_reset)
            || others.iter().any(|o| near(r.seven_day.resets_at, *o))
        {
            continue;
        }
        if best.is_none_or(|b| r.observed_at > b.observed_at) {
            best = Some(r);
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(sid: &str, five: (f64, i64), seven: (f64, i64)) -> String {
        format!(
            r#"{{"session_id":"{sid}","model":{{"id":"claude-opus-5-5"}},"rate_limits":{{"five_hour":{{"used_percentage":{},"resets_at":{}}},"seven_day":{{"used_percentage":{},"resets_at":{}}}}}}}"#,
            five.0, five.1, seven.0, seven.1
        )
    }

    fn scratch() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    #[test]
    fn a_status_line_object_with_both_windows_parses() {
        let now = 1_795_900_000;
        let (sid, r) = parse_payload(
            &payload("ab-12_c", (40.0, now + 10_800), (24.0, now + 300_000)),
            now,
        )
        .expect("parses");
        assert_eq!(sid, "ab-12_c");
        assert_eq!(r.observed_at, now);
        assert_eq!(r.five_hour.used_percentage, 40.0);
        assert_eq!(r.seven_day.resets_at, now + 300_000);
    }

    #[test]
    fn an_object_before_the_first_reply_or_with_a_bad_value_is_refused() {
        let now = 1_795_900_000;
        assert!(parse_payload(r#"{"session_id":"a","model":{}}"#, now).is_none());
        assert!(
            parse_payload(
                r#"{"session_id":"a","rate_limits":{"five_hour":{"used_percentage":4,"resets_at":9}}}"#,
                now
            )
            .is_none(),
            "a reading without its 7d window cannot be matched to an account"
        );
        assert!(parse_payload(&payload("a", (140.0, 9), (1.0, 9)), now).is_none());
        assert!(parse_payload(&payload("../x", (1.0, 9), (1.0, 9)), now).is_none());
        assert!(parse_payload("not json", now).is_none());
    }

    #[test]
    fn the_newest_reading_of_the_matching_account_wins() {
        let dir = scratch();
        let now = 1_795_900_000;
        let week = now + 300_000;
        save_in(
            dir.path(),
            &payload("s1", (30.0, now + 9_000), (20.0, week)),
            now - 100,
        )
        .unwrap();
        save_in(
            dir.path(),
            &payload("s2", (41.0, now + 9_000), (24.0, week + 1)),
            now - 10,
        )
        .unwrap();
        // Another account's session, newer still.
        save_in(
            dir.path(),
            &payload("s3", (90.0, now + 9_000), (80.0, week + 50_000)),
            now - 1,
        )
        .unwrap();
        let r = newest_matching(dir.path(), week, &[week + 50_000], now).expect("match");
        assert_eq!(r.five_hour.used_percentage, 41.0);
        assert_eq!(r.observed_at, now - 10);
    }

    #[test]
    fn a_stale_ambiguous_or_lapsed_reading_is_skipped() {
        let dir = scratch();
        let now = 1_795_900_000;
        let week = now + 300_000;
        save_in(
            dir.path(),
            &payload("old", (30.0, now + 9_000), (20.0, week)),
            now - FEED_MAX_AGE_SECS - 1,
        )
        .unwrap();
        assert!(
            newest_matching(dir.path(), week, &[], now).is_none(),
            "stale"
        );
        save_in(
            dir.path(),
            &payload("amb", (30.0, now + 9_000), (20.0, week)),
            now - 5,
        )
        .unwrap();
        assert!(
            newest_matching(dir.path(), week, &[week + 30], now).is_none(),
            "two accounts share the reset hour: no attribution"
        );
        save_in(
            dir.path(),
            &payload("amb", (30.0, now - 1), (20.0, week)),
            now - 5,
        )
        .unwrap();
        assert!(
            newest_matching(dir.path(), week, &[], now).is_none(),
            "5h lapsed"
        );
        assert!(
            newest_matching(dir.path(), week + 3_600, &[], now).is_none(),
            "no match"
        );
    }

    #[test]
    fn a_reading_two_minutes_off_the_stored_reset_is_not_matched() {
        let dir = scratch();
        let now = 1_795_900_000;
        let week = now + 300_000;
        save_in(
            dir.path(),
            &payload("s", (30.0, now + 9_000), (20.0, week + 120)),
            now - 5,
        )
        .unwrap();
        assert!(newest_matching(dir.path(), week, &[], now).is_none());
    }

    #[test]
    fn only_a_session_on_the_global_login_saves() {
        let global = Path::new("/home/u/.claude");
        assert!(saves_for(None, global, false));
        assert!(saves_for(Some(std::ffi::OsStr::new("")), global, false));
        assert!(saves_for(Some(global.as_os_str()), global, false));
        assert!(
            !saves_for(
                Some(std::ffi::OsStr::new("/home/u/.clauth/profiles/b/rt-1")),
                global,
                false
            ),
            "a session on its own login may run on any account"
        );
        assert!(
            !saves_for(None, global, true),
            "a token in the environment logs the session in as any account"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn statusline_feed_refuses_alternate_login_environment() {
        const TEST_HOME: &str = "CLAUTH_TEST_STATUSLINE_FEED_HOME";
        if let Some(path) = std::env::var_os(TEST_HOME) {
            crate::profile::set_home_override(path.into());
            run().expect("run the status-line command");
            return;
        }

        let dir = scratch();
        let input = dir.path().join("input.json");
        let reading = dir.path().join(".clauth/statusline/test-session.json");
        std::fs::write(&input, payload("test-session", (40.0, 100), (24.0, 200)))
            .expect("write status-line payload");
        let run_with = |env: &[(&str, &str)]| {
            let output = crate::testutil::reentry_command(
                "usage::statusline_feed::tests::statusline_feed_refuses_alternate_login_environment",
                &[],
            )
            .env_clear()
            .env(TEST_HOME, dir.path())
            .envs(env.iter().copied())
            .stdin(std::fs::File::open(&input).expect("open status-line payload"))
            .status()
            .expect("re-enter the test binary");
            assert!(output.success(), "status-line command exited {output}");
        };

        run_with(&[]);
        std::fs::remove_file(&reading).expect("global login must save the reading");

        let mut saved_with = Vec::new();
        for (key, value) in [
            ("CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR", "4"),
            ("CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR", "4"),
            ("CLAUDE_SECURESTORAGE_CONFIG_DIR", "/another/login"),
            ("CLAUDE_CODE_GATEWAY_TOKEN_FILE_DESCRIPTOR", "4"),
            ("CLAUDE_BG_AUTH_SNAPSHOT_PATH", "/another/login.json"),
        ] {
            run_with(&[(key, value)]);
            if reading.exists() {
                std::fs::remove_file(&reading).expect("remove the unexpected reading");
                saved_with.push(key);
            }
        }
        assert!(
            saved_with.is_empty(),
            "saved with alternate login: {saved_with:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn statusline_feed_checks_the_session_environment_before_it_was_scrubbed() {
        let dir = scratch();
        let input = dir.path().join("input.json");
        let reading = dir.path().join(".clauth/statusline/test-session.json");
        std::fs::write(&input, payload("test-session", (40.0, 100), (24.0, 200)))
            .expect("write status-line payload");
        for own_login in [true, false] {
            let mut command = std::process::Command::new("sleep");
            command.arg("30").env_clear();
            if own_login {
                command.env("CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR", "4");
            }
            let mut session = command.spawn().expect("start the fixture session");
            let result = crate::testutil::reentry_command(
                "usage::statusline_feed::tests::statusline_feed_refuses_alternate_login_environment",
                &[],
            )
            .env_clear()
            .env("CLAUTH_TEST_STATUSLINE_FEED_HOME", dir.path())
            .env("CLAUDE_PID", session.id().to_string())
            .stdin(std::fs::File::open(&input).expect("open status-line payload"))
            .status();
            session.kill().expect("stop fixture process");
            session.wait().expect("reap fixture process");

            assert!(result.expect("re-enter the test binary").success());
            assert_eq!(
                reading.exists(),
                !own_login,
                "the parent credential suppresses the reading"
            );
        }
    }

    #[test]
    fn a_day_old_reading_is_removed() {
        let dir = scratch();
        let now = 1_795_900_000;
        let p = save_in(
            dir.path(),
            &payload("gone", (1.0, now + 9), (1.0, now + 99)),
            now - REAP_AFTER_SECS - 1,
        )
        .unwrap();
        assert!(newest_matching(dir.path(), now + 99, &[], now).is_none());
        assert!(!p.exists(), "reaped");
    }
}
