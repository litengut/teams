//! Opening OneNote files and links in Nox via the `nox://onenote/open` URL API.

use gpui_kit::App;
use url::Url;

pub const SCHEME: &str = "nox";
const NOX_HOST: &str = "onenote";
const NOX_OPEN_PATH: &str = "/open";
const NOX_PROBE_URL: &str = "nox://onenote/open";
pub const MAX_URL_LEN: usize = 8192;

/// Information known about a OneNote item when the user clicks it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OneNoteTarget<'a> {
    pub url: Option<&'a str>,
    pub web_url: Option<&'a str>,
    pub title: Option<&'a str>,
    pub section: Option<&'a str>,
    pub page_id: Option<&'a str>,
}

/// True when the OS has a registered handler for the `nox://` URL scheme.
pub fn is_installed() -> bool {
    crate::open_link::has_url_handler(NOX_PROBE_URL)
}

/// True when `name` has a OneNote file extension (`.one` or `.onetoc2`) with a non-empty stem.
pub fn is_onenote_file_name(name: &str) -> bool {
    strip_onenote_extension(name).is_some()
}

/// True when `raw` points to a OneNote notebook, section or page.
pub fn is_onenote_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('\\')
        || trimmed.bytes().any(|byte| byte.is_ascii_control())
    {
        return false;
    }
    if let Some(inner) = strip_onenote_scheme(trimmed) {
        return safe_https_url(inner).is_some();
    }
    let Some(url) = safe_https_url(trimmed) else {
        return false;
    };
    let host = host_of(&url);
    if host == "graph.microsoft.com" {
        return false;
    }
    if is_onenote_site(&url) {
        return !is_non_notebook_onenote_site_path(url.path());
    }
    let raw_path = url.path().to_ascii_lowercase();
    if host == "1drv.ms" && raw_path.starts_with("/o/") {
        return true;
    }
    if raw_path.contains("/:o:/")
        || raw_path.contains("/_layouts/15/onenote.aspx")
        || raw_path.contains("/_layouts/onenote.aspx")
    {
        return true;
    }
    if let Some(last) = url.path_segments().and_then(|mut s| s.next_back())
        && is_onenote_file_name(&decode_utf8(last))
    {
        return true;
    }
    let is_microsoft_doc_host = host == "onedrive.live.com" || is_sharepoint(&url);
    url.query_pairs().any(|(key, value)| {
        if key.eq_ignore_ascii_case("file") {
            return is_onenote_file_name(&value);
        }
        if key.eq_ignore_ascii_case("app") && is_microsoft_doc_host {
            return value.trim().eq_ignore_ascii_case("onenote");
        }
        if key.eq_ignore_ascii_case("wd") {
            let hints = extract_wd_target(&value);
            return hints.section.is_some() || hints.page_id.is_some();
        }
        false
    })
}

fn host_of(url: &Url) -> String {
    url.host_str()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

fn is_sharepoint(url: &Url) -> bool {
    let host = host_of(url);
    host.ends_with(".sharepoint.com") || host.ends_with(".sharepoint-df.com")
}

fn is_onenote_site(url: &Url) -> bool {
    let host = host_of(url);
    host == "onenote.com" || host.ends_with(".onenote.com")
}

/// True when the path, or the `id` of a library page, leads to a folder below a SharePoint site:
/// a notebook is one. Sharing links (`/:o:/…`), site roots and pages are not folders.
fn names_sharepoint_folder(url: &Url) -> bool {
    let is_folder = |path: &str| {
        let lower = path.to_ascii_lowercase();
        let parts: Vec<_> = lower.split('/').filter(|part| !part.is_empty()).collect();
        let below_site = match parts.first() {
            Some(&("sites" | "teams" | "personal")) => parts.len() > 2,
            Some(first) => parts.len() > 1 && !first.starts_with(':'),
            None => false,
        };
        below_site
            && !parts
                .iter()
                .any(|part| matches!(*part, "_layouts" | "_api" | "_vti_bin" | "forms"))
            && !parts
                .last()
                .is_some_and(|last| last.ends_with(".aspx") || last.ends_with(".onetoc2"))
    };
    is_sharepoint(url)
        && (is_folder(&decode_utf8(url.path()))
            || url.query_pairs().any(|(key, value)| {
                key.eq_ignore_ascii_case("id") && value.starts_with('/') && is_folder(&value)
            }))
}

fn is_non_notebook_onenote_site_path(path: &str) -> bool {
    let trimmed = path.trim_end_matches('/').to_ascii_lowercase();
    matches!(
        trimmed.as_str(),
        "" | "/download" | "/signin" | "/hrd" | "/about" | "/features" | "/pricing"
    )
}

/// Validates a `nox://onenote/open?...` URL so `open_link` accepts only safe Nox deep links.
pub(crate) fn is_valid_nox_url(url: &Url) -> bool {
    if url.scheme() != SCHEME
        || url.host_str() != Some(NOX_HOST)
        || url.path() != NOX_OPEN_PATH
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.fragment().is_some()
        || url.as_str().contains('\\')
        || url.as_str().len() > MAX_URL_LEN
    {
        return false;
    }
    let mut has_target = false;
    for (key, value) in url.query_pairs() {
        if !matches!(
            key.as_ref(),
            "url" | "webUrl" | "pageId" | "title" | "section"
        ) {
            return false;
        }
        if value.contains('\\') || value.bytes().any(|byte| byte.is_ascii_control()) {
            return false;
        }
        let trimmed = value.trim();
        if matches!(key.as_ref(), "url" | "webUrl") {
            if safe_https_url(trimmed).is_none() {
                return false;
            }
            has_target = true;
        } else if matches!(key.as_ref(), "pageId" | "title") && !trimmed.is_empty() {
            has_target = true;
        }
    }
    has_target
}

/// Builds a `nox://onenote/open?...` URL from a OneNote target and any hints embedded in its URLs.
/// `None` when Nox could not find the item: it knows synced SharePoint notebooks by page id, path
/// and name, and resolves no sharing links. Such an item belongs in the browser.
pub fn build_open_url(target: &OneNoteTarget<'_>) -> Option<String> {
    let had_url_input = target.url.is_some_and(|raw| !raw.trim().is_empty())
        || target.web_url.is_some_and(|raw| !raw.trim().is_empty());
    let primary = target
        .url
        .and_then(|raw| safe_https_url(strip_onenote_scheme(raw.trim()).unwrap_or(raw.trim())));
    let secondary = target.web_url.and_then(|raw| safe_https_url(raw.trim()));
    let (primary_url, web_url) = match (primary, secondary) {
        (Some(url), Some(web)) if url.as_str() != web.as_str() => (Some(url), Some(web)),
        (Some(url), _) => (Some(url), None),
        (None, Some(web)) => (Some(web), None),
        (None, None) => (None, None),
    };
    if had_url_input && primary_url.is_none() {
        return None;
    }

    let mut hints = ExtractedHints::default();
    if let Some(url) = &primary_url {
        hints.merge(extract_hints(url));
    }
    if let Some(url) = &web_url {
        hints.merge(extract_hints(url));
    }

    let raw_title = target
        .title
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let title_file_stem = raw_title.and_then(strip_onenote_extension);
    let title_section_stem = raw_title.and_then(strip_section_extension);

    let page_id = target
        .page_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| extract_uuid(value).unwrap_or_else(|| value.to_owned()))
        .or(hints.page_id);
    let section = target
        .section
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or(hints.section)
        .or_else(|| title_section_stem.map(str::to_owned));
    let title = match raw_title {
        Some(value) if title_file_stem.is_none() => Some(value.to_owned()),
        _ => hints.title.or_else(|| title_file_stem.map(str::to_owned)),
    };

    let urls = || primary_url.iter().chain(&web_url);
    if had_url_input
        && !urls().any(is_sharepoint)
        && !(page_id.is_some() && urls().any(is_onenote_site))
    {
        return None;
    }
    if page_id.is_none()
        && title.is_none()
        && section.is_none()
        && !urls().any(names_sharepoint_folder)
    {
        return None;
    }

    let mut built = Url::parse(NOX_PROBE_URL).ok()?;
    {
        let mut pairs = built.query_pairs_mut();
        if let Some(url) = &primary_url {
            pairs.append_pair("url", url.as_str());
        }
        if let Some(url) = &web_url {
            pairs.append_pair("webUrl", url.as_str());
        }
        if let Some(page_id) = &page_id {
            pairs.append_pair("pageId", page_id);
        }
        if let Some(title) = &title {
            pairs.append_pair("title", title);
        }
        if let Some(section) = &section {
            pairs.append_pair("section", section);
        }
    }

    is_valid_nox_url(&built).then(|| built.into())
}

/// Opens `target` in Nox if Nox is installed on this machine. Returns `true` when dispatched.
pub fn open_onenote(cx: &mut App, target: &OneNoteTarget<'_>) -> bool {
    let Some(nox_url) = build_open_url(target) else {
        return false;
    };
    if !is_installed() {
        return false;
    }
    crate::open_link::open_url_direct(cx, &nox_url);
    true
}

#[derive(Default)]
struct ExtractedHints {
    page_id: Option<String>,
    title: Option<String>,
    section: Option<String>,
}

impl ExtractedHints {
    fn merge(&mut self, other: ExtractedHints) {
        if self.page_id.is_none() {
            self.page_id = other.page_id;
        }
        if self.title.is_none() {
            self.title = other.title;
        }
        if self.section.is_none() {
            self.section = other.section;
        }
    }
}

fn extract_hints(url: &Url) -> ExtractedHints {
    let mut hints = ExtractedHints::default();
    if let Some(fragment) = url.fragment() {
        hints.merge(extract_fragment_hints(fragment));
    }
    for (key, value) in url.query_pairs() {
        if key.eq_ignore_ascii_case("wd") {
            hints.merge(extract_wd_target(&value));
        } else if key.eq_ignore_ascii_case("file")
            && hints.section.is_none()
            && let Some(stem) = strip_section_extension(&value)
        {
            hints.section = Some(stem.to_owned());
        }
    }
    if hints.section.is_none() {
        hints.section = extract_path_section(url);
    }
    hints
}

fn extract_fragment_hints(fragment: &str) -> ExtractedHints {
    let mut hints = ExtractedHints::default();
    for (index, part) in fragment.split('&').enumerate() {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if index == 0 && !trimmed.contains('=') && !trimmed.eq_ignore_ascii_case("end") {
            let decoded = decode_utf8(trimmed);
            let clean = decoded.trim();
            if !clean.is_empty() {
                hints.title = Some(clean.to_owned());
            }
            continue;
        }
        if let Some((key, value)) = trimmed.split_once('=')
            && key.trim().eq_ignore_ascii_case("page-id")
        {
            hints.page_id = extract_uuid(&decode_utf8(value));
        }
    }
    hints
}

fn extract_wd_target(wd: &str) -> ExtractedHints {
    let mut hints = ExtractedHints::default();
    let trimmed = wd.trim();
    let Some(rest) = trimmed.strip_prefix("target(").or_else(|| {
        trimmed
            .as_bytes()
            .get(..7)
            .filter(|prefix| prefix.eq_ignore_ascii_case(b"target("))
            .map(|_| &trimmed[7..])
    }) else {
        return hints;
    };
    let inner = rest.strip_suffix(')').unwrap_or(rest);
    let mut saw_section = false;
    for segment in inner.split('/') {
        let Some((name, id_part)) = segment.split_once('|') else {
            continue;
        };
        let name = decode_utf8(name).trim().to_owned();
        if let Some(stem) = strip_section_extension(&name) {
            hints.section = Some(stem.to_owned());
            saw_section = true;
            // Any earlier segment was a section group, not the page.
            hints.title = None;
            hints.page_id = None;
        } else if saw_section || hints.section.is_none() {
            if !name.is_empty() {
                hints.title = Some(name);
            }
            if let Some(id) = extract_uuid(id_part) {
                hints.page_id = Some(id);
            }
        }
    }
    hints
}

fn extract_path_section(url: &Url) -> Option<String> {
    let segments = url.path_segments()?;
    for segment in segments.rev() {
        let decoded = decode_utf8(segment);
        if let Some(stem) = strip_section_extension(&decoded) {
            return Some(stem.to_owned());
        }
    }
    None
}

fn strip_onenote_scheme(raw: &str) -> Option<&str> {
    raw.as_bytes()
        .get(..8)
        .filter(|prefix| prefix.eq_ignore_ascii_case(b"onenote:"))
        .map(|_| &raw[8..])
}

fn strip_section_extension(name: &str) -> Option<&str> {
    strip_suffix_ignore_ascii_case(name.trim(), ".one")
}

fn strip_onenote_extension(name: &str) -> Option<&str> {
    let trimmed = name.trim();
    strip_suffix_ignore_ascii_case(trimmed, ".one")
        .or_else(|| strip_suffix_ignore_ascii_case(trimmed, ".onetoc2"))
}

fn strip_suffix_ignore_ascii_case<'a>(text: &'a str, suffix: &str) -> Option<&'a str> {
    let split = text.len().checked_sub(suffix.len())?;
    if split == 0 || !text.as_bytes()[split..].eq_ignore_ascii_case(suffix.as_bytes()) {
        return None;
    }
    let stem = text[..split].trim();
    (!stem.is_empty()).then_some(stem)
}

fn safe_https_url(raw: &str) -> Option<Url> {
    if raw.contains('\\') || raw.bytes().any(|byte| byte.is_ascii_control()) {
        return None;
    }
    let parsed = Url::parse(raw).ok()?;
    (parsed.scheme() == "https"
        && parsed.host_str().is_some_and(|host| !host.is_empty())
        && parsed.username().is_empty()
        && parsed.password().is_none())
    .then_some(parsed)
}

fn decode_utf8(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
        {
            decoded.push((high << 4) | low);
            index += 3;
            continue;
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Finds the first standard `8-4-4-4-12` hex UUID in `text` and returns it lowercased.
fn extract_uuid(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    if bytes.len() < 36 {
        return None;
    }
    for start in 0..=bytes.len() - 36 {
        let candidate = &bytes[start..start + 36];
        if candidate[8] == b'-'
            && candidate[13] == b'-'
            && candidate[18] == b'-'
            && candidate[23] == b'-'
            && candidate
                .iter()
                .enumerate()
                .all(|(i, b)| matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit())
        {
            return std::str::from_utf8(candidate)
                .ok()
                .map(str::to_ascii_lowercase);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query_map(raw: &str) -> std::collections::HashMap<String, String> {
        Url::parse(raw)
            .unwrap()
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect()
    }

    #[test]
    fn recognizes_onenote_urls_and_ignores_other_links() {
        for url in [
            "onenote:https://contoso.sharepoint.com/sites/Math/Homework.one",
            "ONENOTE:https://contoso.sharepoint.com/sites/Math/Homework.one#Week%201&end",
            "https://contoso.sharepoint.com/sites/Math/Shared%20Documents/Homework.one",
            "https://contoso.sharepoint.com/sites/Math/Homework.one?web=1",
            "https://contoso.sharepoint.com/sites/Math/Open%20Notebook.onetoc2",
            "https://contoso.sharepoint.com/:o:/s/Math/Eabc123?e=xyz",
            "https://1drv.ms/o/s!AbCdEfGhIjKl",
            "https://onedrive.live.com/edit.aspx?resid=123&app=OneNote",
            "https://www.onenote.com/notebooks/abc",
            "https://onenote.com/classnotebook",
            "https://contoso.sharepoint.com/sites/Math/_layouts/15/OneNote.aspx?id=1",
            "https://contoso.sharepoint.com/sites/Math/_layouts/OneNote.aspx?id=1",
            "https://contoso.sharepoint.com/sites/Math/_layouts/15/Doc.aspx?sourcedoc=%7B1%7D&wd=target(Homework.one%7Caaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee%2FWeek%203%7C12345678-9abc-4def-b012-3456789abcde%2F)",
            "https://contoso.sharepoint.com/sites/Math/_layouts/15/WopiFrame.aspx?file=Notes.one",
        ] {
            assert!(is_onenote_url(url), "expected OneNote URL: {url}");
        }

        for url in [
            "https://contoso.sharepoint.com/sites/Math/Report.docx",
            "https://contoso.sharepoint.com/sites/Math/OneNote/Syllabus.pdf",
            "https://example.com/onenote/tips",
            "https://example.com/.one",
            "https://www.onenote.com/",
            "https://www.onenote.com/download",
            "https://www.onenote.com/signin",
            "https://contoso.sharepoint.com/:w:/s/Math/Eabc123",
            "https://contoso.sharepoint.com/sites/Math/_layouts/15/Doc.aspx?sourcedoc=%7B1%7D",
            "https://graph.microsoft.com/v1.0/sites/s/onenote/pages/p",
            "https://example.com/some-one-page",
            "onenote:\\\\203.0.113.5\\share\\n.one",
            "onenote:file:///C:/n.one",
            "nox://onenote/open?url=https%3A%2F%2Fonenote.com%2Fnotebooks%2F1",
            "mailto:someone@onenote.com",
        ] {
            assert!(!is_onenote_url(url), "expected non-OneNote URL: {url}");
        }
    }

    #[test]
    fn builds_nox_url_from_assignment_client_and_web_links() {
        let client = "onenote:https://school.sharepoint.com/sites/Math/SiteAssets/Class/Homework.one#Week%203&section-id={AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE}&page-id={12345678-9ABC-4DEF-B012-3456789ABCDE}&end";
        let web = "https://school.sharepoint.com/sites/Math/_layouts/15/Doc.aspx?sourcedoc=1";
        let built = build_open_url(&OneNoteTarget {
            url: Some(client),
            web_url: Some(web),
            title: Some("Week 3"),
            ..Default::default()
        })
        .unwrap();

        assert!(built.starts_with("nox://onenote/open?"));
        let params = query_map(&built);
        assert_eq!(
            params.get("url").map(String::as_str),
            Some(&client["onenote:".len()..])
        );
        assert_eq!(params.get("webUrl").map(String::as_str), Some(web));
        assert_eq!(
            params.get("pageId").map(String::as_str),
            Some("12345678-9abc-4def-b012-3456789abcde")
        );
        assert_eq!(params.get("title").map(String::as_str), Some("Week 3"));
        assert_eq!(params.get("section").map(String::as_str), Some("Homework"));
    }

    #[test]
    fn builds_nox_url_from_sharepoint_wd_target_with_section_group() {
        let url = "https://school.sharepoint.com/sites/Math/_layouts/15/Doc.aspx?sourcedoc=%7B1%7D&wd=target(Group%7Cbbbbbbbb-bbbb-cccc-dddd-eeeeeeeeeeee%2FHomework.one%7Caaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee%2FPage%20A%7C12345678-9abc-4def-b012-3456789abcde%2F)";
        let built = build_open_url(&OneNoteTarget {
            url: Some(url),
            ..Default::default()
        })
        .unwrap();
        let params = query_map(&built);
        assert_eq!(params.get("url").map(String::as_str), Some(url));
        assert_eq!(
            params.get("pageId").map(String::as_str),
            Some("12345678-9abc-4def-b012-3456789abcde")
        );
        assert_eq!(params.get("title").map(String::as_str), Some("Page A"));
        assert_eq!(params.get("section").map(String::as_str), Some("Homework"));
    }

    #[test]
    fn strips_one_extension_for_section_and_keeps_onetoc2_out_of_section() {
        let built = build_open_url(&OneNoteTarget {
            url: Some(
                "https://school.sharepoint.com/sites/Physics/Shared%20Documents/Lecture%204.one",
            ),
            title: Some("Lecture 4.one"),
            ..Default::default()
        })
        .unwrap();
        let params = query_map(&built);
        assert_eq!(params.get("section").map(String::as_str), Some("Lecture 4"));
        assert_eq!(params.get("title").map(String::as_str), Some("Lecture 4"));

        let toc = build_open_url(&OneNoteTarget {
            url: Some("https://school.sharepoint.com/sites/Physics/Open%20Notebook.onetoc2"),
            title: Some("Open Notebook.onetoc2"),
            ..Default::default()
        })
        .unwrap();
        let toc_params = query_map(&toc);
        assert_eq!(toc_params.get("section"), None);
        assert_eq!(
            toc_params.get("title").map(String::as_str),
            Some("Open Notebook")
        );
    }

    #[test]
    fn leaves_links_that_nox_cannot_find_to_the_browser() {
        let build = |url, title| {
            build_open_url(&OneNoteTarget {
                url: Some(url),
                title,
                ..Default::default()
            })
        };
        for url in [
            "https://contoso.sharepoint.com/:o:/s/Math/Eabc123?e=xyz",
            "https://contoso.sharepoint.com/sites/Math/_layouts/15/Doc.aspx?sourcedoc=%7B1%7D",
            "https://contoso.sharepoint.com/sites/Math/Open%20Notebook.onetoc2",
            "https://contoso.sharepoint.com/sites/Math",
        ] {
            assert_eq!(build(url, None), None, "{url}");
            assert!(build(url, Some("Homework")).is_some(), "{url}");
        }
        // Not SharePoint: a name could match an unrelated page there.
        for url in [
            "https://1drv.ms/o/s!AbCdEfGhIjKl",
            "https://onedrive.live.com/edit.aspx?resid=123&app=OneNote",
            "https://www.onenote.com/notebooks/abc",
            "https://onenote.com/classnotebook",
            "https://example.com/Notes.one",
        ] {
            assert_eq!(build(url, None), None, "{url}");
            assert_eq!(build(url, Some("Homework")), None, "{url}");
        }
        for url in [
            "https://contoso.sharepoint.com/sites/Math/SiteAssets/Class%20Notebook",
            "https://contoso.sharepoint.com/sites/Math/Shared%20Documents/Forms/AllItems.aspx?id=%2Fsites%2FMath%2FShared%20Documents%2FClass%20Notebook",
            "https://contoso.sharepoint.com/sites/Math/Homework.one",
            "https://www.onenote.com/notebooks/abc#Week%203&page-id={12345678-9ABC-4DEF-B012-3456789ABCDE}&end",
        ] {
            assert!(build(url, None).is_some(), "{url}");
        }
    }

    #[test]
    fn returns_none_when_given_non_https_url_instead_of_dropping_it() {
        assert_eq!(
            build_open_url(&OneNoteTarget {
                url: Some("http://intranet.example/Notes.one"),
                title: Some("Notes.one"),
                ..Default::default()
            }),
            None
        );
    }

    #[test]
    fn rejects_unsafe_or_empty_nox_urls() {
        for raw in [
            "nox://onenote/open",
            "nox://evil/open?url=https%3A%2F%2Fonenote.com",
            "nox://onenote/delete?url=https%3A%2F%2Fonenote.com",
            "nox://onenote/open?url=file%3A%2F%2F%2Fetc%2Fpasswd",
            "nox://onenote/open?url=http%3A%2F%2Fexample.com%2Fa.one",
            "nox://onenote/open?url=https%3A%2F%2Fuser%3Apass%40example.com%2Fa.one",
            "nox://onenote/open?url=https%3A%2F%2Fexample.com%0D%0A%2Fa.one",
            "nox://onenote/open?webUrl=javascript%3Aalert(1)",
            "nox://user@onenote/open?title=Hi",
            "nox://onenote:8080/open?title=Hi",
            "nox://onenote/open?title=\\\\203.0.113.5\\s",
            "nox://onenote/open?title=%5C%5C203.0.113.5%5Cs",
            "nox://onenote/open?title=Hi&extra=file:///etc/passwd",
            "nox://onenote/open?title=Hi#fragment",
        ] {
            let parsed = Url::parse(raw);
            assert!(
                parsed.is_err() || !is_valid_nox_url(&parsed.unwrap()),
                "should reject: {raw}"
            );
        }
    }

    #[test]
    fn recognizes_onenote_file_names_including_multibyte_utf8() {
        assert!(is_onenote_file_name("Homework.one"));
        assert!(is_onenote_file_name("Homework.ONE"));
        assert!(is_onenote_file_name("Open Notebook.onetoc2"));
        assert!(is_onenote_file_name("日本語.one"));
        assert!(!is_onenote_file_name("日本語"));
        assert!(!is_onenote_file_name("Résumé.md"));
        assert!(!is_onenote_file_name("Übung"));
        assert!(!is_onenote_file_name(".one"));
        assert!(!is_onenote_file_name("notes.docx"));
        assert!(!is_onenote_file_name("one"));
    }
}
