use super::*;
use serde_json::Value;
use url::Url;

/// Teams web is granted this one, not `Notes.Read.All`, so asking to read alone never gets a token.
const NOTES_SCOPE: &str = "Notes.ReadWrite.All";

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkFile {
    #[serde(default, deserialize_with = "text")]
    pub display_name: String,
    #[serde(rename = "@odata.type")]
    kind: Option<String>,
    pub file_url: Option<String>,
    pub link: Option<String>,
    page_url: Option<String>,
    section_url: Option<String>,
    web_url: Option<String>,
    file: Option<Value>,
}

fn text<'de, D: serde::Deserializer<'de>>(source: D) -> std::result::Result<String, D::Error> {
    Ok(Option::<String>::deserialize(source)?.unwrap_or_default())
}

#[derive(Clone, Debug, PartialEq)]
pub enum Attachment {
    Drive {
        drive_id: String,
        item_id: String,
    },
    Link {
        web: Option<String>,
        client: Option<String>,
    },
    Shares(String),
}

fn https(raw: &str) -> Option<Url> {
    Url::parse(raw).ok().filter(|url| {
        url.scheme() == "https" && url.username().is_empty() && url.password().is_none()
    })
}

fn graph(url: &Url) -> bool {
    url.host_str()
        .is_some_and(|host| host.trim_end_matches('.') == "graph.microsoft.com")
}

fn browser_link(raw: &str) -> Option<String> {
    https(raw).filter(|url| !graph(url)).map(Into::into)
}

impl WorkFile {
    fn urls(&self) -> impl Iterator<Item = &str> {
        [
            self.page_url.as_deref(),
            self.section_url.as_deref(),
            self.file_url.as_deref(),
            self.link.as_deref(),
            self.web_url.as_deref(),
            self.file.as_ref().and_then(|v| v.get("odataid")?.as_str()),
        ]
        .into_iter()
        .flatten()
    }

    pub fn is_onenote(&self) -> bool {
        let name_is_onenote = {
            let trimmed = self.display_name.trim().as_bytes();
            (trimmed.len() > 4 && trimmed[trimmed.len() - 4..].eq_ignore_ascii_case(b".one"))
                || (trimmed.len() > 8
                    && trimmed[trimmed.len() - 8..].eq_ignore_ascii_case(b".onetoc2"))
        };
        name_is_onenote
            || self.page_url.is_some()
            || self.section_url.is_some()
            || self
                .kind
                .as_ref()
                .is_some_and(|k| k.to_ascii_lowercase().contains("onenote"))
            || self.urls().any(|raw| {
                let lower = raw.to_ascii_lowercase();
                lower.starts_with("onenote:")
                    || lower.contains("/onenote/")
                    || lower.contains("/:o:/")
                    || https(raw).is_some_and(|url| {
                        let path = url.path().to_ascii_lowercase();
                        path.ends_with(".one")
                            || path.ends_with(".onetoc2")
                            || url
                                .host_str()
                                .is_some_and(|h| h == "onenote.com" || h.ends_with(".onenote.com"))
                    })
            })
    }

    /// A browser can open the shared file even when the native download needs a new session.
    pub fn sharepoint_link(&self) -> Option<String> {
        self.urls()
            .filter_map(https)
            .find(|url| {
                url.host_str()
                    .is_some_and(|host| host.ends_with(".sharepoint.com"))
            })
            .map(Into::into)
    }

    pub(super) fn is_drive_item(&self, id: &str) -> bool {
        self.urls()
            .filter_map(https)
            .filter_map(|url| drive_item(&url))
            .any(|(_, item)| item == id)
    }

    pub fn has_target(&self) -> bool {
        self.urls().next().is_some() || self.is_onenote()
    }

    pub async fn resolve(&self, session: &Session) -> Result<Attachment> {
        let note = self.is_onenote();
        let mut metadata = None;
        let mut web = None;
        let mut client = None;
        for raw in self.urls() {
            if let Some(inner) = raw.strip_prefix("onenote:") {
                if let Some(link) = browser_link(inner) {
                    client = Some(raw.to_owned());
                    web.get_or_insert(link);
                }
                continue;
            }
            let Some(url) = https(raw) else {
                // An old plain link still opens in the browser; no credentials go with it.
                if Url::parse(raw).is_ok_and(|url| url.scheme() == "http") {
                    web.get_or_insert(raw.to_owned());
                }
                continue;
            };
            if graph(&url) {
                if let Some(target) = graph_target(&url) {
                    match target {
                        Target::Drive(drive_id, item_id) if !note => {
                            return Ok(Attachment::Drive { drive_id, item_id });
                        }
                        _ => metadata = Some(target),
                    }
                }
            } else {
                web.get_or_insert(url.to_string());
            }
        }
        if web.is_none()
            && let Some(target) = metadata
        {
            let (url, scope) = match target {
                Target::Note(path) => (
                    format!("{}{path}?$select=links", session::GRAPH),
                    NOTES_SCOPE,
                ),
                Target::Drive(d, i) => (
                    format!(
                        "{}/v1.0/drives/{}/items/{}?$select=webUrl",
                        session::GRAPH,
                        submission::segment(&d)?,
                        submission::segment(&i)?
                    ),
                    "Files.ReadWrite",
                ),
            };
            let answer = session
                .send(Request::get(url), &Scope::graph(scope))
                .await?;
            return links(&answer.body);
        }
        if !note
            && self.file_url.is_some()
            && let Some(link) = &web
            && https(link).and_then(|u| u.host_str().map(|h| h.ends_with(".sharepoint.com")))
                == Some(true)
        {
            return Ok(Attachment::Shares(link.clone()));
        }
        if note && client.is_none() {
            client = web.as_ref().map(|url| format!("onenote:{url}"));
        }
        Ok(Attachment::Link { web, client })
    }
}

fn links(body: &Value) -> Result<Attachment> {
    let web = body
        .pointer("/links/oneNoteWebUrl/href")
        .or_else(|| body.get("webUrl"))
        .and_then(Value::as_str)
        .and_then(browser_link);
    let client = body
        .pointer("/links/oneNoteClientUrl/href")
        .and_then(Value::as_str)
        .filter(|raw| {
            raw.strip_prefix("onenote:")
                .and_then(browser_link)
                .is_some()
        })
        .map(str::to_owned);
    Ok(Attachment::Link { web, client })
}

/// The drive and item a Graph link names.
pub(super) fn drive_item(url: &Url) -> Option<(String, String)> {
    match graph_target(url)? {
        Target::Drive(drive, item) => Some((drive, item)),
        Target::Note(_) => None,
    }
}

#[derive(Debug, PartialEq)]
enum Target {
    Drive(String, String),
    Note(String),
}

// Never forward a resource's arbitrary URL, query or fragment with session credentials.
fn graph_target(url: &Url) -> Option<Target> {
    if !graph(url) || url.port().is_some() {
        return None;
    }
    let parts: Vec<_> = url.path_segments()?.collect();
    let decode = |s: &str| {
        let id = percent_encoding::percent_decode_str(s).decode_utf8().ok()?;
        (!matches!(id.as_ref(), "" | "." | "..") && !id.contains(['/', '\\', '?', '#', '%']))
            .then(|| id.into_owned())
    };
    match parts.as_slice() {
        ["v1.0" | "beta", "drives", drive, "items", item]
        | ["v1.0" | "beta", "drives", drive, "items", item, "content"] => {
            Some(Target::Drive(decode(drive)?, decode(item)?))
        }
        [
            "v1.0" | "beta",
            "sites" | "groups" | "users",
            owner,
            "onenote",
            "pages" | "sections" | "notebooks",
            id,
        ] => {
            decode(owner)?;
            decode(id)?;
            Some(Target::Note(url.path().into()))
        }
        [
            "v1.0" | "beta",
            "me",
            "onenote",
            "pages" | "sections" | "notebooks",
            id,
        ] => {
            decode(id)?;
            Some(Target::Note(url.path().into()))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn download_fallback_uses_only_sharepoint_web_links() {
        let mut file = WorkFile::default();
        file.file_url = Some("https://graph.microsoft.com/v1.0/drives/d/items/i".into());
        for url in [
            "https://school.sharepoint.com.example.org/file",
            "http://school.sharepoint.com/file",
            "https://user@school.sharepoint.com/file",
        ] {
            file.web_url = Some(url.into());
            assert_eq!(file.sharepoint_link(), None);
        }
        file.web_url = Some("https://school.sharepoint.com/Example.java".into());
        assert_eq!(file.sharepoint_link(), file.web_url);
    }

    #[test]
    fn drive_metadata_is_never_a_browser_link() {
        let raw = "https://graph.microsoft.com/v1.0/drives/b%21abc/items/abc123?ignored=true";
        assert_eq!(
            graph_target(&https(raw).unwrap()),
            Some(Target::Drive("b!abc".into(), "abc123".into()))
        );
        assert_eq!(browser_link(raw), None);
        for raw in [
            "https://graph.microsoft.com/v1.0/me/messages",
            "https://graph.microsoft.com/v1.0/drives/d/items/a%2Fb",
            "https://example.org/v1.0/drives/d/items/a",
        ] {
            assert_eq!(graph_target(&https(raw).unwrap()), None);
        }
    }

    #[test]
    fn notebook_pages_use_their_client_and_browser_links() {
        let raw = "https://graph.microsoft.com/v1.0/sites/s/onenote/pages/p";
        let file: WorkFile =
            serde_json::from_value(json!({"displayName":"Page","fileUrl":raw})).unwrap();
        assert!(file.is_onenote());
        assert_eq!(
            graph_target(&https(raw).unwrap()),
            Some(Target::Note("/v1.0/sites/s/onenote/pages/p".into()))
        );
        let web = "https://school.example/page";
        let client = "onenote:https://school.example/notebook.one#page";
        assert_eq!(
            links(
                &json!({"links":{"oneNoteWebUrl":{"href":web},"oneNoteClientUrl":{"href":client}}})
            )
            .unwrap(),
            Attachment::Link {
                web: Some(web.into()),
                client: Some(client.into())
            }
        );
        assert_eq!(
            links(&json!({"webUrl":raw})).unwrap(),
            Attachment::Link {
                web: None,
                client: None
            }
        );
    }
}
