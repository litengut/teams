use gpui_kit::App;
use url::Url;

const WEB_SCHEMES: [&str; 2] = ["https", "http"];
const PLAIN_SCHEMES: [&str; 5] = ["mailto", "tel", "sip", "callto", "msteams"];
const OFFICE_SCHEMES: [&str; 8] = [
    "ms-word",
    "ms-excel",
    "ms-powerpoint",
    "ms-visio",
    "ms-access",
    "ms-project",
    "ms-publisher",
    "ms-infopath",
];

pub fn openable_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    let scheme = url.scheme();
    // The whole text after the scheme, query and fragment included: the handler gets all of it.
    let target = url.as_str().split_once(':').map_or("", |(_, rest)| rest);
    let allowed = if WEB_SCHEMES.contains(&scheme) {
        url.host_str().is_some_and(|host| !host.is_empty())
    } else if PLAIN_SCHEMES.contains(&scheme) {
        url.host().is_none() && !target.contains('\\')
    } else if scheme == "onenote" {
        !target.contains('\\') && web_document(target).is_some()
    } else if scheme == crate::nox::SCHEME {
        crate::nox::is_valid_nox_url(&url)
    } else if OFFICE_SCHEMES.contains(&scheme) {
        // Only `<command>[|<command>…]|u|<https document>`: other `|` arguments could hide a UNC path.
        matches!(
            target.split('|').collect::<Vec<_>>()[..],
            [ref commands @ .., "u", document]
                if !commands.is_empty()
                    && commands.iter().all(|command| {
                        !command.is_empty() && command.bytes().all(|b| b.is_ascii_alphanumeric())
                    })
                    && !document.contains('\\')
                    && web_document(document).is_some()
        )
    } else {
        false
    };
    allowed.then(|| url.into())
}

/// The raw text must already be the parsed form: Office gets the raw text, so a form the
/// parser rewrites (`https:\\host\share`) would be checked as one thing and opened as another.
fn web_document(document: &str) -> Option<Url> {
    let parsed = Url::parse(document).ok()?;
    // Case-insensitive: the parser lowercases the host, which changes nothing Office sees.
    (parsed.scheme() == "https"
        && parsed.host_str().is_some()
        && parsed.as_str().eq_ignore_ascii_case(document))
    .then_some(parsed)
}

pub fn is_openable_url(raw: &str) -> bool {
    openable_url(raw).is_some()
}

/// Validates `raw` and, when it is a OneNote URL Nox can find and Nox is installed, rewrites it to a
/// `nox://onenote/open` deep link.
pub fn resolve_for_open(raw: &str) -> Option<String> {
    resolve_for_open_with(raw, crate::nox::is_installed)
}

fn resolve_for_open_with(raw: &str, nox_installed: impl FnOnce() -> bool) -> Option<String> {
    let url = openable_url(raw)?;
    if crate::nox::is_onenote_url(&url)
        && let Some(nox_url) = crate::nox::build_open_url(&crate::nox::OneNoteTarget {
            url: Some(&url),
            ..Default::default()
        })
        && nox_installed()
    {
        return Some(nox_url);
    }
    Some(url)
}

pub fn open_url(cx: &mut App, raw: &str) {
    match resolve_for_open(raw) {
        Some(url) => cx.open_url(&url),
        None => crate::diagnostics::record(format!("refused to open a link: {}", scheme_of(raw))),
    }
}

/// Validates and opens `raw` directly without rewriting OneNote URLs to Nox. Use for explicit
/// "Open in browser" actions or URLs that have already been resolved.
pub fn open_url_direct(cx: &mut App, raw: &str) {
    match openable_url(raw) {
        Some(url) => cx.open_url(&url),
        None => crate::diagnostics::record(format!("refused to open a link: {}", scheme_of(raw))),
    }
}

/// True when the OS has a registered handler for the URL scheme of `raw`.
pub fn has_url_handler(raw: &str) -> bool {
    let Some(scheme) = valid_scheme(raw) else {
        return false;
    };
    has_scheme_handler(raw.trim(), scheme)
}

fn valid_scheme(raw: &str) -> Option<&str> {
    let (scheme, _) = raw.trim().split_once(':')?;
    let mut bytes = scheme.bytes();
    let first = bytes.next()?;
    (first.is_ascii_alphabetic()
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')))
    .then_some(scheme)
}

#[cfg(target_os = "macos")]
fn has_scheme_handler(raw: &str, _scheme: &str) -> bool {
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::{NSString, NSURL};
    NSURL::URLWithString(&NSString::from_str(raw)).is_some_and(|url| {
        NSWorkspace::sharedWorkspace()
            .URLForApplicationToOpenURL(&url)
            .is_some()
    })
}

/// Looks up the handlers a click may ask for, so the answer is there before the first one.
pub fn prepare_url_handlers() {
    // Only Linux has to run a program for it.
    #[cfg(target_os = "linux")]
    for scheme in [crate::nox::SCHEME, "onenote"] {
        SCHEME_HANDLERS.answer(scheme);
    }
}

#[cfg(target_os = "linux")]
static SCHEME_HANDLERS: std::sync::LazyLock<SchemeHandlers> =
    std::sync::LazyLock::new(|| SchemeHandlers::new(probe_scheme_handler));

/// Never waits: `xdg-mime` runs in the background and its last answer counts. Until the first one
/// is there, no handler is known.
#[cfg(target_os = "linux")]
fn has_scheme_handler(_raw: &str, scheme: &str) -> bool {
    SCHEME_HANDLERS.answer(&scheme.to_ascii_lowercase())
}

#[cfg(target_os = "linux")]
struct SchemeHandlers {
    probe: fn(&str) -> bool,
    known: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, KnownHandler>>>,
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct KnownHandler {
    present: bool,
    checked: Option<std::time::Instant>,
    checking: bool,
}

#[cfg(target_os = "linux")]
impl SchemeHandlers {
    /// An older answer still counts, but the next click gets a new one.
    const FRESH: std::time::Duration = std::time::Duration::from_secs(10);

    fn new(probe: fn(&str) -> bool) -> Self {
        Self {
            probe,
            known: Default::default(),
        }
    }

    fn answer(&self, scheme: &str) -> bool {
        let mut known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        let entry = known.entry(scheme.to_owned()).or_default();
        let present = entry.present;
        if entry.checking || entry.checked.is_some_and(|at| at.elapsed() < Self::FRESH) {
            return present;
        }
        let (probe, answers, name) = (self.probe, self.known.clone(), scheme.to_owned());
        entry.checking = std::thread::Builder::new()
            .name("scheme-handler".into())
            .spawn(move || {
                let present = probe(&name);
                let checked = Some(std::time::Instant::now());
                answers.lock().unwrap_or_else(|e| e.into_inner()).insert(
                    name,
                    KnownHandler {
                        present,
                        checked,
                        checking: false,
                    },
                );
            })
            .is_ok();
        present
    }
}

#[cfg(target_os = "linux")]
fn probe_scheme_handler(scheme: &str) -> bool {
    let mime = format!("x-scheme-handler/{scheme}");
    match std::process::Command::new("xdg-mime")
        .args(["query", "default", &mime])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
    {
        Ok(output) => output.status.success() && !output.stdout.trim_ascii().is_empty(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => has_xdg_mime_handler(&mime),
        Err(_) => false,
    }
}

#[cfg(target_os = "linux")]
fn has_xdg_mime_handler(mime: &str) -> bool {
    let mut config_dirs = Vec::new();
    let mut app_dirs = Vec::new();
    if let Some(base) = directories::BaseDirs::new() {
        config_dirs.push(base.config_dir().to_path_buf());
        app_dirs.push(base.data_dir().join("applications"));
    }
    let data_dirs = std::env::var_os("XDG_DATA_DIRS")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    for dir in std::env::split_paths(&data_dirs) {
        app_dirs.push(dir.join("applications"));
    }
    has_xdg_mime_handler_in(&config_dirs, &app_dirs, mime)
}

#[cfg(target_os = "linux")]
fn has_xdg_mime_handler_in(
    config_dirs: &[std::path::PathBuf],
    app_dirs: &[std::path::PathBuf],
    mime: &str,
) -> bool {
    let prefix = format!("{mime}=");
    let file_registers = |path: &std::path::Path| {
        std::fs::read_to_string(path).is_ok_and(|content| {
            let mut active_section = false;
            for line in content.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if trimmed.starts_with('[') && trimmed.ends_with(']') {
                    active_section = matches!(
                        trimmed,
                        "[Default Applications]" | "[Added Associations]" | "[MIME Cache]"
                    );
                    continue;
                }
                if active_section
                    && trimmed
                        .strip_prefix(&prefix)
                        .is_some_and(|rest| rest.split(';').any(|entry| !entry.trim().is_empty()))
                {
                    return true;
                }
            }
            false
        })
    };
    if config_dirs
        .iter()
        .any(|dir| file_registers(&dir.join("mimeapps.list")))
    {
        return true;
    }
    for dir in app_dirs {
        if file_registers(&dir.join("mimeapps.list")) || file_registers(&dir.join("mimeinfo.cache"))
        {
            return true;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "desktop")
                && std::fs::read_to_string(&path).is_ok_and(|content| {
                    content.lines().any(|line| {
                        line.trim_start()
                            .strip_prefix("MimeType=")
                            .is_some_and(|types| {
                                types
                                    .split(';')
                                    .any(|item| item.trim().eq_ignore_ascii_case(mime))
                            })
                    })
                })
            {
                return true;
            }
        }
    }
    false
}

#[cfg(windows)]
fn has_scheme_handler(_raw: &str, scheme: &str) -> bool {
    use windows::Win32::System::Registry::{
        HKEY_CLASSES_ROOT, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegGetValueW,
    };
    use windows::core::PCWSTR;
    let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain(std::iter::once(0)).collect() };
    let root_key = wide(scheme);
    let url_protocol = wide("URL Protocol");
    let command_key = wide(&format!("{scheme}\\shell\\open\\command"));
    let mut command_size: u32 = 0;
    unsafe {
        RegGetValueW(
            HKEY_CLASSES_ROOT,
            PCWSTR(root_key.as_ptr()),
            PCWSTR(url_protocol.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            None,
        )
        .is_ok()
            && RegGetValueW(
                HKEY_CLASSES_ROOT,
                PCWSTR(command_key.as_ptr()),
                PCWSTR::null(),
                RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
                None,
                None,
                Some(&mut command_size),
            )
            .is_ok()
            && command_size > size_of::<u16>() as u32
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn has_scheme_handler(_raw: &str, _scheme: &str) -> bool {
    false
}

fn scheme_of(raw: &str) -> &str {
    raw.trim()
        .split_once(':')
        .map_or("no scheme", |(scheme, _)| scheme)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_mail_and_teams_links_open() {
        for url in [
            "https://contoso.sharepoint.com/x.pdf",
            "http://intranet.example/x",
            "mailto:someone@example.com",
            "tel:+491234",
            "msteams:/l/chat/0/0",
            "onenote:https://contoso.sharepoint.com/n.one",
            "nox://onenote/open?url=https%3A%2F%2Fcontoso.sharepoint.com%2Fn.one",
            "ms-word:ofe|u|https://contoso.sharepoint.com/a.docx",
            "ms-word:ofe|ofc|u|https://contoso.sharepoint.com/a.docx",
            "ms-word:ofe|u|https://contoso.sharepoint.com/a.docx?web=1",
            "mailto:someone@example.com?subject=Hi",
        ] {
            assert!(is_openable_url(url), "{url}");
        }
    }

    #[test]
    fn files_shares_and_local_handlers_do_not_open() {
        for url in [
            "\\\\203.0.113.5\\s\\x.lnk",
            "file:///C:/Windows/System32/calc.exe",
            "file://203.0.113.5/s/x.lnk",
            "search-ms:query=x&crumb=location:\\\\203.0.113.5\\s",
            "javascript:alert(1)",
            "ms-msdt:/id x",
            "ms-word:ofe|u|\\\\203.0.113.5\\s\\a.docx",
            "ms-word:ofe|u|\\\\203.0.113.5\\s\\a.docx|s|https://contoso.sharepoint.com/x",
            "ms-word:ofe|u|https://contoso.sharepoint.com/a.docx|u|\\\\203.0.113.5\\s\\a.docx",
            "ms-word:ofe|u|file:///C:/a.docx",
            "ms-word:ofe|u|https:\\\\203.0.113.5\\s\\a.docx",
            "ms-word:|u|https://contoso.sharepoint.com/a.docx",
            "ms-word:ofe|u|http://203.0.113.5/a.docx",
            "mailto:\\\\203.0.113.5\\s",
            "onenote:\\\\203.0.113.5\\s\\n.one",
            "onenote://203.0.113.5/s/n.one",
            "onenote:file:///C:/n.one",
            "onenote:https://contoso.sharepoint.com/n.one?x=\\\\203.0.113.5\\s",
            "nox://onenote/open?url=file%3A%2F%2F%2FC%3A%2Fn.one",
            "nox://evil/open?url=https%3A%2F%2Fcontoso.sharepoint.com%2Fn.one",
            "ms-word:ofe|u|https://contoso.sharepoint.com/a.docx?|u|\\\\203.0.113.5\\s\\a.docx",
            "ms-word:ofe|u|https://contoso.sharepoint.com/a.docx#|u|\\\\203.0.113.5\\s\\a.docx",
            "ms-word:ofe|u|https://contoso.sharepoint.com/a.docx?x=\\\\203.0.113.5\\s",
            "mailto:a@example.com?body=\\\\203.0.113.5\\s",
            "C:\\Windows\\System32\\calc.exe",
            "",
        ] {
            assert!(!is_openable_url(url), "{url}");
        }
    }

    #[test]
    fn resolve_for_open_redirects_onenote_urls_only_when_nox_is_installed() {
        let url = "https://contoso.sharepoint.com/sites/Math/Notes.one";
        assert_eq!(resolve_for_open_with(url, || false).as_deref(), Some(url));
        let rewritten = resolve_for_open_with(url, || true).unwrap();
        assert!(rewritten.starts_with("nox://onenote/open?"));
        // Already-rewritten Nox URLs pass through without re-checking installation.
        assert_eq!(
            resolve_for_open_with(&rewritten, || panic!("should not re-probe")).as_deref(),
            Some(rewritten.as_str())
        );
        // Regular web URLs are never rewritten and never probe Nox.
        assert_eq!(
            resolve_for_open_with("https://contoso.sharepoint.com/sites/Math/Doc.docx", || {
                panic!("should not probe for non-OneNote URL")
            })
            .as_deref(),
            Some("https://contoso.sharepoint.com/sites/Math/Doc.docx")
        );
        // A sharing link says nothing Nox could look up, so the browser opens it.
        let share = "https://contoso.sharepoint.com/:o:/s/Math/Eabc123?e=xyz";
        assert_eq!(
            resolve_for_open_with(share, || true).as_deref(),
            Some(share)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn looking_up_a_handler_never_waits_for_the_probe() {
        use std::time::{Duration, Instant};
        static RELEASE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let held = RELEASE.lock().unwrap();
        let handlers = SchemeHandlers::new(|scheme| {
            drop(RELEASE.lock());
            scheme == "nox"
        });
        // The probe hangs: a click gets "no handler" at once and the browser opens.
        assert!(!handlers.answer("nox"));
        assert!(!handlers.answer("nox"));
        drop(held);
        let start = Instant::now();
        while !handlers.answer("nox") {
            assert!(start.elapsed() < Duration::from_secs(10), "no answer");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn xdg_fallback_detects_nox_scheme_handler_in_desktop_or_mimeapps() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let apps = temp.path().join("applications");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(&apps).unwrap();

        assert!(!has_xdg_mime_handler_in(
            std::slice::from_ref(&config),
            std::slice::from_ref(&apps),
            "x-scheme-handler/nox"
        ));

        std::fs::write(
            config.join("mimeapps.list"),
            "[Removed Associations]\nx-scheme-handler/nox=nox.desktop;\n",
        )
        .unwrap();
        assert!(!has_xdg_mime_handler_in(
            std::slice::from_ref(&config),
            std::slice::from_ref(&apps),
            "x-scheme-handler/nox"
        ));

        std::fs::write(
            apps.join("nox.desktop"),
            "[Desktop Entry]\nName=Nox\nMimeType=x-scheme-handler/nox;x-scheme-handler/nox-onenote;\n",
        )
        .unwrap();
        assert!(has_xdg_mime_handler_in(
            std::slice::from_ref(&config),
            std::slice::from_ref(&apps),
            "x-scheme-handler/nox"
        ));
    }

    #[test]
    fn every_url_the_app_opens_goes_through_this_module() {
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut offenders = Vec::new();
        visit(&crates, &mut offenders);
        assert!(
            offenders.is_empty(),
            "use app_base::open_link::open_url instead of cx.open_url: {offenders:#?}"
        );
    }

    fn visit(directory: &std::path::Path, offenders: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().is_some_and(|name| name != "target") {
                    visit(&path, offenders);
                }
                continue;
            }
            if path.extension().is_none_or(|extension| extension != "rs")
                || path.ends_with("ui/base/src/open_link.rs")
            {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            for (number, line) in text.lines().enumerate() {
                if line.contains("cx.open_url(") {
                    offenders.push(format!("{}:{}", path.display(), number + 1));
                }
            }
        }
    }
}
