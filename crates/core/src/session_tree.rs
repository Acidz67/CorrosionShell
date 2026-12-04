//! The saved-sessions tree shown in the sidebar.
//!
//! Folders are slash-separated paths ("Work/Prod") stored in
//! [`SessionProfile::group`]. This module turns a flat list of profiles plus
//! the known folders into the rows of a tree, applies the search filter, and
//! parses "quick connect" text such as `deploy@web01:2222`.
//!
//! Nothing here depends on a specific protocol, so new session kinds show up
//! in the tree without changes.

use std::collections::{BTreeSet, HashSet};

use uuid::Uuid;

use crate::{AuthMethod, Protocol, SessionProfile};

/// Separator between folder names in a path.
pub const FOLDER_SEP: char = '/';

/// Clean up a folder path typed by the user: trims every segment and drops
/// empty ones, so `" Work / Prod/ "` becomes `"Work/Prod"`.
pub fn normalize_folder(path: &str) -> String {
    path.split(FOLDER_SEP)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

/// The folder that contains `path`, or `None` for a top-level folder.
pub fn parent_folder(path: &str) -> Option<&str> {
    path.rfind(FOLDER_SEP).map(|i| &path[..i])
}

/// The last segment of a folder path, shown as the folder's label.
pub fn folder_name(path: &str) -> &str {
    path.rfind(FOLDER_SEP).map_or(path, |i| &path[i + 1..])
}

/// Whether `path` is `folder` itself or somewhere below it.
pub fn is_in_folder(path: &str, folder: &str) -> bool {
    path == folder
        || (path.len() > folder.len()
            && path.starts_with(folder)
            && path[folder.len()..].starts_with(FOLDER_SEP))
}

/// `"a/b/c"` yields `"a"`, `"a/b"` and `"a/b/c"`.
pub fn folder_and_ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.char_indices()
        .filter(|&(_, c)| c == FOLDER_SEP)
        .map(|(i, _)| &path[..i])
        .chain((!path.is_empty()).then_some(path))
}

/// Join a parent folder (or the root, `None`) and a child name.
pub fn join_folder(parent: Option<&str>, name: &str) -> String {
    match parent.filter(|p| !p.is_empty()) {
        Some(p) => normalize_folder(&format!("{p}/{name}")),
        None => normalize_folder(name),
    }
}

/// Short lowercase name of a protocol, as used in the search filter and in
/// quick-connect URLs ("ssh", "sftp", ...).
pub fn protocol_key(protocol: Protocol) -> String {
    format!("{protocol:?}").to_lowercase()
}

/// One visible row of the sidebar tree, in display order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeRow {
    Folder {
        /// Full path, e.g. "Work/Prod".
        path: String,
        depth: usize,
        expanded: bool,
        /// Sessions in this folder and all subfolders (only matching ones
        /// while a search is active).
        sessions: usize,
    },
    Session {
        id: Uuid,
        depth: usize,
    },
}

impl TreeRow {
    pub fn depth(&self) -> usize {
        match self {
            TreeRow::Folder { depth, .. } | TreeRow::Session { depth, .. } => *depth,
        }
    }
}

/// Whether `profile` matches every whitespace-separated term of `filter`
/// (case-insensitive) in its name, host, user, folder or protocol.
pub fn matches_filter(profile: &SessionProfile, filter: &str) -> bool {
    let haystack = format!(
        "{}\n{}\n{}\n{}\n{}\n{}@{}:{}",
        profile.name,
        profile.host,
        profile.username,
        profile.group.as_deref().unwrap_or(""),
        protocol_key(profile.protocol),
        profile.username,
        profile.host,
        profile.port,
    )
    .to_lowercase();
    filter
        .split_whitespace()
        .all(|term| haystack.contains(&term.to_lowercase()))
}

/// Build the visible rows.
///
/// * `folders`: folders that exist even when empty (folders used by a
///   profile, and their parents, are always included).
/// * `collapsed`: folder paths whose contents are hidden.
/// * `filter`: search text. While it is non-empty, only matching sessions
///   and the folders leading to them are shown, all expanded.
///
/// Within a folder, subfolders come first, then sessions, each sorted by
/// name ignoring case.
pub fn build_tree(
    profiles: &[SessionProfile],
    folders: &[String],
    collapsed: &HashSet<String>,
    filter: &str,
) -> Vec<TreeRow> {
    let filtering = !filter.trim().is_empty();
    let visible: Vec<&SessionProfile> = profiles
        .iter()
        .filter(|p| !filtering || matches_filter(p, filter))
        .collect();
    let group_of = |p: &SessionProfile| normalize_folder(p.group.as_deref().unwrap_or(""));

    let mut all_folders = BTreeSet::new();
    let explicit = folders.iter().map(|f| normalize_folder(f));
    let used = visible.iter().map(|p| group_of(p));
    let sources: Vec<String> = if filtering {
        used.collect()
    } else {
        explicit.chain(profiles.iter().map(&group_of)).collect()
    };
    for f in &sources {
        for a in folder_and_ancestors(f) {
            all_folders.insert(a.to_owned());
        }
    }

    let mut rows = Vec::new();
    emit(
        &mut rows,
        None,
        0,
        &all_folders,
        &visible,
        &group_of,
        collapsed,
        filtering,
    );
    rows
}

#[allow(clippy::too_many_arguments)]
fn emit(
    rows: &mut Vec<TreeRow>,
    folder: Option<&str>,
    depth: usize,
    all_folders: &BTreeSet<String>,
    visible: &[&SessionProfile],
    group_of: &dyn Fn(&SessionProfile) -> String,
    collapsed: &HashSet<String>,
    filtering: bool,
) {
    let here = folder.unwrap_or("");

    let mut children: Vec<&String> = all_folders
        .iter()
        .filter(|f| parent_folder(f).unwrap_or("") == here && f.as_str() != here)
        .collect();
    children.sort_by_key(|f| (folder_name(f).to_lowercase(), f.as_str()));
    for child in children {
        let expanded = filtering || !collapsed.contains(child.as_str());
        let sessions = visible
            .iter()
            .filter(|p| is_in_folder(&group_of(p), child))
            .count();
        rows.push(TreeRow::Folder {
            path: child.clone(),
            depth,
            expanded,
            sessions,
        });
        if expanded {
            emit(
                rows,
                Some(child),
                depth + 1,
                all_folders,
                visible,
                group_of,
                collapsed,
                filtering,
            );
        }
    }

    let mut sessions: Vec<&&SessionProfile> =
        visible.iter().filter(|p| group_of(p) == here).collect();
    sessions.sort_by_key(|p| (p.name.to_lowercase(), p.id));
    rows.extend(
        sessions
            .into_iter()
            .map(|p| TreeRow::Session { id: p.id, depth }),
    );
}

/// Sessions in `folder` and its subfolders, in tree order.
pub fn sessions_in_folder(profiles: &[SessionProfile], folder: &str) -> Vec<Uuid> {
    let folder = normalize_folder(folder);
    let rows = build_tree(profiles, &[], &HashSet::new(), "");
    let mut inside = false;
    let mut out = Vec::new();
    let mut folder_depth = 0;
    for row in rows {
        match row {
            TreeRow::Folder { path, depth, .. } => {
                if path == folder {
                    inside = true;
                    folder_depth = depth;
                } else if inside && depth <= folder_depth {
                    break;
                }
            }
            TreeRow::Session { id, depth } => {
                if inside && depth <= folder_depth {
                    break;
                }
                if inside {
                    out.push(id);
                }
            }
        }
    }
    out
}

/// Parse quick-connect text: `[protocol://][user@]host[:port]`.
///
/// Returns an unsaved profile, or `None` if the text does not look like a
/// host name (so ordinary search words are not mistaken for hosts). Without
/// a scheme the protocol is SSH. SSH logins use the agent when one is
/// running and fall back to a password prompt.
pub fn parse_quick_connect(text: &str) -> Option<SessionProfile> {
    let text = text.trim();
    if text.is_empty() || text.contains(char::is_whitespace) {
        return None;
    }
    let (protocol, rest) = match text.split_once("://") {
        Some((scheme, rest)) => {
            let protocol = match scheme.to_lowercase().as_str() {
                "ssh" => Protocol::Ssh,
                "sftp" => Protocol::Sftp,
                "ftp" => Protocol::Ftp,
                "ftps" => Protocol::Ftps,
                "rdp" => Protocol::Rdp,
                _ => return None,
            };
            (Some(protocol), rest.trim_end_matches('/'))
        }
        None => (None, text),
    };
    let (user, host_port) = match rest.rsplit_once('@') {
        Some((u, hp)) if !u.is_empty() => (Some(u), hp),
        Some(_) => return None,
        None => (None, rest),
    };
    let (host, port) = split_host_port(host_port)?;
    let looks_like_host = protocol.is_some()
        || user.is_some()
        || port.is_some()
        || host.contains('.')
        || host.contains(':')
        || host.eq_ignore_ascii_case("localhost");
    if host.is_empty() || !looks_like_host || !host.chars().all(valid_host_char) {
        return None;
    }

    let protocol = protocol.unwrap_or(Protocol::Ssh);
    let mut p = SessionProfile::new(text, protocol, host);
    if let Some(port) = port {
        p.port = port;
    }
    if let Some(user) = user {
        p.username = user.to_owned();
    }
    p.auth = match protocol {
        Protocol::Ssh | Protocol::Sftp if std::env::var_os("SSH_AUTH_SOCK").is_some() => {
            AuthMethod::Agent
        }
        Protocol::Ftp | Protocol::Ftps if user.is_none() => AuthMethod::Anonymous,
        _ => AuthMethod::Password,
    };
    Some(p)
}

fn valid_host_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '%')
}

/// `host`, `host:22`, `[::1]:22` or a bare IPv6 address.
fn split_host_port(s: &str) -> Option<(&str, Option<u16>)> {
    if let Some(rest) = s.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        return match after {
            "" => Some((host, None)),
            _ => Some((host, Some(after.strip_prefix(':')?.parse().ok()?))),
        };
    }
    match s.split_once(':') {
        // More than one colon: a bare IPv6 address, no port.
        Some((_, rest)) if rest.contains(':') => Some((s, None)),
        Some((host, port)) => Some((host, Some(port.parse().ok().filter(|&p| p > 0)?))),
        None => Some((s, None)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(name: &str, group: Option<&str>) -> SessionProfile {
        let mut p = SessionProfile::new(name, Protocol::Ssh, format!("{name}.example.com"));
        p.group = group.map(Into::into);
        p
    }

    fn render(rows: &[TreeRow], profiles: &[SessionProfile]) -> Vec<String> {
        rows.iter()
            .map(|r| match r {
                TreeRow::Folder {
                    path,
                    depth,
                    expanded,
                    sessions,
                } => format!(
                    "{}{} {} ({sessions})",
                    "  ".repeat(*depth),
                    if *expanded { "v" } else { ">" },
                    folder_name(path)
                ),
                TreeRow::Session { id, depth } => format!(
                    "{}- {}",
                    "  ".repeat(*depth),
                    profiles.iter().find(|p| p.id == *id).unwrap().name
                ),
            })
            .collect()
    }

    fn sample() -> Vec<SessionProfile> {
        vec![
            profile("zeta", None),
            profile("web01", Some("Work/Prod")),
            profile("alpha", None),
            profile("db01", Some("Work/Prod")),
            profile("staging", Some("Work")),
            profile("pi", Some("home")),
        ]
    }

    #[test]
    fn folders_first_then_sessions_sorted() {
        let profiles = sample();
        let rows = build_tree(&profiles, &["Empty".into()], &HashSet::new(), "");
        assert_eq!(
            render(&rows, &profiles),
            [
                "v Empty (0)",
                "v home (1)",
                "  - pi",
                "v Work (3)",
                "  v Prod (2)",
                "    - db01",
                "    - web01",
                "  - staging",
                "- alpha",
                "- zeta",
            ]
        );
    }

    #[test]
    fn collapsed_folders_hide_children() {
        let profiles = sample();
        let collapsed = HashSet::from(["Work/Prod".to_owned(), "home".to_owned()]);
        let rows = build_tree(&profiles, &[], &collapsed, "");
        assert_eq!(
            render(&rows, &profiles),
            [
                "> home (1)",
                "v Work (3)",
                "  > Prod (2)",
                "  - staging",
                "- alpha",
                "- zeta",
            ]
        );
    }

    #[test]
    fn filter_shows_matches_and_their_folders_expanded() {
        let profiles = sample();
        let collapsed = HashSet::from(["Work".to_owned()]);
        let rows = build_tree(&profiles, &["Empty".into()], &collapsed, "WEB");
        assert_eq!(
            render(&rows, &profiles),
            ["v Work (1)", "  v Prod (1)", "    - web01"]
        );
        // All terms must match; folder names are searchable.
        let rows = build_tree(&profiles, &[], &HashSet::new(), "prod db");
        assert_eq!(
            render(&rows, &profiles),
            ["v Work (1)", "  v Prod (1)", "    - db01"]
        );
        assert!(build_tree(&profiles, &[], &HashSet::new(), "nothing").is_empty());
    }

    #[test]
    fn sessions_in_folder_is_recursive() {
        let profiles = sample();
        let names: Vec<_> = sessions_in_folder(&profiles, "Work")
            .into_iter()
            .map(|id| profiles.iter().find(|p| p.id == id).unwrap().name.clone())
            .collect();
        assert_eq!(names, ["db01", "web01", "staging"]);
        assert!(sessions_in_folder(&profiles, "Wor").is_empty());
    }

    #[test]
    fn folder_paths() {
        assert_eq!(normalize_folder(" Work / Prod/ "), "Work/Prod");
        assert_eq!(normalize_folder("//"), "");
        assert_eq!(parent_folder("a/b/c"), Some("a/b"));
        assert_eq!(parent_folder("a"), None);
        assert_eq!(folder_name("a/b/c"), "c");
        assert!(is_in_folder("a/b", "a"));
        assert!(is_in_folder("a", "a"));
        assert!(!is_in_folder("ab", "a"));
        assert_eq!(
            folder_and_ancestors("a/b/c").collect::<Vec<_>>(),
            ["a", "a/b", "a/b/c"]
        );
        assert_eq!(folder_and_ancestors("").count(), 0);
        assert_eq!(join_folder(Some("a"), " b "), "a/b");
        assert_eq!(join_folder(None, "b"), "b");
    }

    #[test]
    fn quick_connect() {
        let p = parse_quick_connect("deploy@web01.example.com:2222").unwrap();
        assert_eq!(
            (p.protocol, p.username.as_str(), p.host.as_str(), p.port),
            (Protocol::Ssh, "deploy", "web01.example.com", 2222)
        );
        let p = parse_quick_connect("rdp://admin@10.0.0.5").unwrap();
        assert_eq!((p.protocol, p.port), (Protocol::Rdp, 3389));
        let p = parse_quick_connect("ftp://files.example.org/").unwrap();
        assert_eq!(p.auth, AuthMethod::Anonymous);
        let p = parse_quick_connect("root@[::1]:22").unwrap();
        assert_eq!((p.host.as_str(), p.port), ("::1", 22));
        assert_eq!(parse_quick_connect("fe80::1").unwrap().host, "fe80::1");
        assert_eq!(parse_quick_connect("localhost").unwrap().port, 22);
        // Plain search words are not hosts.
        assert!(parse_quick_connect("prod").is_none());
        assert!(parse_quick_connect("prod db").is_none());
        assert!(parse_quick_connect("host:notaport").is_none());
        assert!(parse_quick_connect("gopher://x").is_none());
        assert!(parse_quick_connect("@host").is_none());
    }
}
