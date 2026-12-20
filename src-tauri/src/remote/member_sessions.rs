//! The devices of "My devices" as saved remote desktop sessions, so that they
//! can be opened from the asset list without any setup. They are made and
//! removed here and nowhere else, and are told apart from the user's own
//! sessions by the id and the host both.

use super::devices::Member;
use crate::database::Database;
use crate::session::{AuthMethod, SessionConfig, SessionType};
use parking_lot::Mutex;
use std::collections::HashSet;

/// What the host of such a session starts with; the rest is the `member` id.
pub const PREFIX: &str = "member:";
/// The group the sessions are shown in.
pub const GROUP: &str = "My devices";
const ID_PREFIX: &str = "device-";

/// A remote desktop session that names a member instead of a device code.
pub fn is_member_session(session: &SessionConfig) -> bool {
    session.session_type == SessionType::RemoteDesktop
        && session
            .host
            .as_deref()
            .is_some_and(|host| host.starts_with(PREFIX))
}

/// One that this module made.
fn is_ours(session: &SessionConfig) -> bool {
    is_member_session(session) && session.id.starts_with(ID_PREFIX)
}

fn session_id(member: &str) -> String {
    format!("{ID_PREFIX}{member}")
}

/// Bring the saved sessions in line with the list: one for every member but
/// this computer, none for anybody else. Whether something changed.
pub fn sync(
    db: &Database,
    sessions: &Mutex<Vec<SessionConfig>>,
    members: &[Member],
    me: &str,
) -> Result<bool, String> {
    let wanted: Vec<&Member> = members.iter().filter(|m| m.member != me).collect();
    let ids: HashSet<String> = wanted.iter().map(|m| session_id(&m.member)).collect();
    let mut sessions = sessions.lock();
    let mut changed = false;
    let stale: Vec<String> = sessions
        .iter()
        .filter(|s| is_ours(s) && !ids.contains(&s.id))
        .map(|s| s.id.clone())
        .collect();
    for id in stale {
        db.delete_session(&id)?;
        db.delete_app_setting_key(&super::manager::unlock_key(&id))?;
        sessions.retain(|s| s.id != id);
        changed = true;
    }
    for member in wanted {
        let id = session_id(&member.member);
        if sessions.iter().any(|s| s.id == id) {
            continue;
        }
        let session = SessionConfig {
            id,
            name: member.name.clone(),
            session_type: SessionType::RemoteDesktop,
            auth_method: AuthMethod::None,
            group: Some(GROUP.to_string()),
            host: Some(format!("{PREFIX}{}", member.member)),
            port: None,
            ..Default::default()
        };
        db.save_session(&session)?;
        sessions.push(session);
        changed = true;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(n: u8) -> Member {
        Member {
            member: format!("{n:032x}"),
            endpoint: format!("{n:064x}"),
            relay: String::new(),
            name: format!("device {n}"),
            code: String::new(),
            added_at: 0,
            added_by: String::new(),
            rev: 0,
        }
    }

    fn own_session(id: &str, host: &str) -> SessionConfig {
        SessionConfig {
            id: id.into(),
            name: "mine".into(),
            session_type: SessionType::RemoteDesktop,
            host: Some(host.into()),
            ..Default::default()
        }
    }

    fn ids(sessions: &Mutex<Vec<SessionConfig>>) -> Vec<String> {
        let mut ids: Vec<_> = sessions.lock().iter().map(|s| s.id.clone()).collect();
        ids.sort();
        ids
    }

    #[test]
    fn sessions_follow_the_list_and_leave_the_users_own_alone() {
        let db = Database::new_in_memory_for_tests().unwrap();
        let mine = [
            own_session("a", "123456789012"),
            // Looks like ours by the host, not by the id.
            own_session("b", "member:00000000000000000000000000000009"),
        ];
        for session in &mine {
            db.save_session(session).unwrap();
        }
        let sessions = Mutex::new(mine.to_vec());
        let me = member(1);
        let list = vec![me.clone(), member(2), member(3)];

        assert!(sync(&db, &sessions, &list, &me.member).unwrap());
        assert_eq!(
            ids(&sessions),
            [
                "a",
                "b",
                &session_id(&member(2).member),
                &session_id(&member(3).member)
            ]
        );
        let made = sessions
            .lock()
            .iter()
            .find(|s| s.id == session_id(&member(2).member))
            .cloned()
            .unwrap();
        assert_eq!(made.group.as_deref(), Some(GROUP));
        assert_eq!(
            made.host.as_deref(),
            Some(&*format!("member:{}", member(2).member))
        );
        assert!(made.password.is_none());
        // The same list again changes nothing, and does not duplicate.
        assert!(!sync(&db, &sessions, &list, &me.member).unwrap());
        assert_eq!(sessions.lock().len(), 4);
        assert_eq!(db.get_sessions().unwrap().len(), 4);

        // One goes, and with the group all of them.
        let list = vec![me.clone(), member(3)];
        assert!(sync(&db, &sessions, &list, &me.member).unwrap());
        assert_eq!(ids(&sessions), ["a", "b", &session_id(&member(3).member)]);
        assert!(sync(&db, &sessions, &[], "").unwrap());
        assert_eq!(ids(&sessions), ["a", "b"]);
        assert_eq!(db.get_sessions().unwrap().len(), 2);
    }

    #[test]
    fn member_hosts_are_told_from_device_codes() {
        assert!(is_member_session(&own_session("x", "member:abc")));
        assert!(!is_member_session(&own_session("x", "123456789012")));
        let mut ssh = own_session("x", "member:abc");
        ssh.session_type = SessionType::Ssh;
        assert!(!is_member_session(&ssh));
    }
}
