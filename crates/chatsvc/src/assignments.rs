//! The service behind the Teams Assignments app: the classes of the signed-in user and the work
//! under each tab, asked for with the filters Teams web sends.

mod attachment;
pub use attachment::{Attachment, WorkFile};
mod submission;
pub use submission::{AssignmentDetail, Resource, Submission};

use chrono::{DateTime, Local, NaiveTime, SecondsFormat, TimeZone as _, Utc};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use session::{Request, Scope, Session};

use crate::error::{Error, Result};
use crate::messages::ensure_success;
use crate::pins::{CsaTransport, SessionTransport};

/// The Teams app id of Assignments, as channel tabs and links name it.
pub const ASSIGNMENTS_APP_ID: &str = "66aeee93-507d-479a-a3ef-8f494af43945";

const BASE_URL: &str = "https://assignments.edu.cloud.microsoft/api/v1.0/edu";
/// The service has its own token, apart from the ones for chat and Graph.
pub const RESOURCE: &str = "8f348934-64be-4bb2-bc16-c54c96789f43";
const STATUS: &str = "microsoft.education.assignments.api.educationAssignmentStatus";
/// What Teams asks for at once.
const PAGE_SIZE: usize = 20;
/// Teams loads more while scrolling; the page here lists up to 200 at once.
const MAX_PAGES: usize = 10;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WorkTab {
    #[default]
    Upcoming,
    ReadyToGrade,
    PastDue,
    Returned,
    Drafts,
    /// A student's side of [`WorkTab::Returned`]: the same work under another name.
    Completed,
}

impl WorkTab {
    fn filter(self, teacher: bool, now: DateTime<Utc>, today: DateTime<Utc>) -> String {
        let assigned = format!("status eq {STATUS}'assigned' and isCompleted eq false");
        match self {
            WorkTab::Upcoming => {
                let waiting = ["assigned", "draft", "pending", "inactive"]
                    .map(|status| format!("status ne {STATUS}'{status}'"))
                    .join(" and ");
                format!(
                    "( ( {assigned} ) or ( {waiting} ) ) and dueDateTime ge {}",
                    timestamp(today)
                )
            }
            WorkTab::ReadyToGrade => format!("{assigned} and anySubmittedState eq true"),
            WorkTab::PastDue => {
                let open = if teacher {
                    " and allTurnedIn eq false"
                } else {
                    ""
                };
                format!("{assigned} and dueDateTime le {}{open}", timestamp(now))
            }
            WorkTab::Returned | WorkTab::Completed => format!(
                "( ( status eq {STATUS}'assigned' and isCompleted eq true ) or ( status eq {STATUS}'inactive' ) )"
            ),
            WorkTab::Drafts => format!("status eq {STATUS}'draft'"),
        }
    }

    fn order(self) -> &'static str {
        match self {
            WorkTab::Upcoming => "dueDateTime asc",
            WorkTab::Drafts => "createdDateTime desc",
            _ => "dueDateTime desc",
        }
    }
}

fn timestamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn start_of_today(now: DateTime<Utc>) -> DateTime<Utc> {
    let midnight = now
        .with_timezone(&Local)
        .date_naive()
        .and_time(NaiveTime::MIN);
    // A clock change at midnight leaves no such time: then the last day counts instead.
    Local
        .from_local_datetime(&midnight)
        .earliest()
        .map_or(now - chrono::Duration::days(1), |time| {
            time.with_timezone(&Utc)
        })
}

/// A class of the signed-in user. Its id is the id of its team.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Class {
    pub id: String,
    #[serde(default, alias = "displayName")]
    pub name: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
}

impl Class {
    pub fn is_teacher(&self) -> bool {
        self.role
            .as_deref()
            .is_some_and(|role| role.eq_ignore_ascii_case("teacher"))
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Assignment {
    pub id: Option<String>,
    #[serde(default)]
    pub class_id: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub due_date_time: Option<DateTime<Utc>>,
    #[serde(default)]
    pub instructions: Option<Instructions>,
    #[serde(default)]
    pub web_url: Option<String>,
}

impl Assignment {
    pub fn teams_link(&self) -> Option<String> {
        if let Some(url) = self.web_url.as_deref().filter(|url| {
            url.starts_with("https://teams.microsoft.com/")
                || url.starts_with("https://teams.cloud.microsoft/")
        }) {
            return Some(url.to_owned());
        }
        // The work feed can omit webUrl. Teams' classroom tab expects the
        // assignment-viewer configuration as JSON inside the context JSON.
        let class = self.class_id.as_deref().filter(|id| !id.is_empty())?;
        let assignment = self.id.as_deref().filter(|id| !id.is_empty())?;
        let target = serde_json::json!({
            "version": "1.0", "action": "navigate", "view": "assignment-viewer",
            "config": {"classes": [{"id": class, "displayName": null, "assignmentIds": [assignment]}]}
        });
        let context =
            serde_json::json!({"subEntityId": target.to_string(), "channelId": null}).to_string();
        let encoded = utf8_percent_encode(&context, NON_ALPHANUMERIC);
        Some(format!(
            "https://teams.microsoft.com/l/entity/{ASSIGNMENTS_APP_ID}/classroom?context={encoded}"
        ))
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Instructions {
    #[serde(default)]
    pub content_type: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
}

/// Reads each item on its own: one odd item must not hide the others.
fn readable<'de, D, T>(source: D) -> std::result::Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: DeserializeOwned,
{
    let values = Option::<Vec<serde_json::Value>>::deserialize(source)?.unwrap_or_default();
    let count = values.len();
    let items: Vec<T> = values
        .into_iter()
        .filter_map(|value| serde_json::from_value(value).ok())
        .collect();
    if items.len() < count {
        log::warn!(
            "assignments: skipped {} unreadable items",
            count - items.len()
        );
    }
    Ok(items)
}

/// As [`readable`], but a list without one readable item is an error rather than an empty list.
fn readable_page<'de, D, T>(source: D) -> std::result::Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: DeserializeOwned,
{
    let values = Vec::<serde_json::Value>::deserialize(source)?;
    let filled = !values.is_empty();
    let items: Vec<T> =
        readable(serde_json::Value::Array(values)).map_err(serde::de::Error::custom)?;
    if filled && items.is_empty() {
        return Err(serde::de::Error::custom("no readable item in the list"));
    }
    Ok(items)
}

#[derive(Deserialize)]
#[serde(bound = "T: DeserializeOwned")]
struct Page<T> {
    #[serde(deserialize_with = "readable_page")]
    value: Vec<T>,
    #[serde(rename = "@odata.nextLink", default)]
    next: Option<String>,
}

pub struct Assignments<T = SessionTransport> {
    transport: T,
}

impl Assignments<SessionTransport> {
    pub fn new(session: &Session) -> Self {
        Self::with_transport(SessionTransport::with_scope(
            session,
            Scope::new(RESOURCE, ".default"),
        ))
    }
}

impl<T: CsaTransport> Assignments<T> {
    pub fn with_transport(transport: T) -> Self {
        Assignments { transport }
    }

    /// Empty for an account without classes.
    pub async fn classes(&self) -> Result<Vec<Class>> {
        self.pages(format!("{BASE_URL}/me/classes")).await
    }

    /// The work under `tab`, of one class or of all, in the order Teams lists it.
    pub async fn work(
        &self,
        tab: WorkTab,
        teacher: bool,
        class_id: Option<&str>,
    ) -> Result<Vec<Assignment>> {
        let mut work: Vec<Assignment> = self
            .pages(work_url(tab, teacher, class_id, Utc::now()))
            .await?;
        if let Some(id) = class_id {
            for item in &mut work {
                item.class_id.get_or_insert_with(|| id.to_owned());
            }
        }
        Ok(work)
    }

    async fn send<Item: DeserializeOwned>(&self, mut request: Request) -> Result<Item> {
        request.headers = [
            ("Accept", "application/json"),
            ("MS-Int-AppID", "assignments-ui"),
            ("Prefer", "AssignmentStatusV2"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .to_vec();
        let answer = self.transport.send(request).await?;
        ensure_success(&answer)?;
        serde_json::from_value(answer.body).map_err(|error| Error::Decode(error.to_string()))
    }

    async fn pages<Item: DeserializeOwned>(&self, first: String) -> Result<Vec<Item>> {
        let mut items = Vec::new();
        let mut next = Some(first);
        for _ in 0..MAX_PAGES {
            // The link comes with the answer: the token goes to this service only.
            let Some(url) = next.filter(|url| url.starts_with(&format!("{BASE_URL}/"))) else {
                break;
            };
            let page: Page<Item> = self.send(Request::get(url)).await?;
            items.extend(page.value);
            next = page.next;
        }
        Ok(items)
    }
}

fn work_url(tab: WorkTab, teacher: bool, class_id: Option<&str>, now: DateTime<Utc>) -> String {
    let encode = |text: &str| utf8_percent_encode(text, NON_ALPHANUMERIC).to_string();
    let path = match class_id {
        Some(id) => format!("classes/{}/assignments", encode(id)),
        None => "me/work".to_owned(),
    };
    format!(
        "{BASE_URL}/{path}?$filter={}&$top={PAGE_SIZE}&$orderby={}",
        encode(&tab.filter(teacher, now, start_of_today(now))),
        encode(tab.order()),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use percent_encoding::percent_decode_str;
    use serde_json::{Value, json};
    use session::ApiResponse;

    use super::*;

    struct Canned {
        answers: Mutex<VecDeque<Value>>,
        urls: Mutex<Vec<String>>,
    }

    impl CsaTransport for &Canned {
        async fn send(&self, request: Request) -> Result<ApiResponse> {
            assert!(
                request
                    .headers
                    .contains(&("MS-Int-AppID".to_owned(), "assignments-ui".to_owned()))
            );
            self.urls.lock().unwrap().push(request.url);
            Ok(ApiResponse {
                status: 200,
                body: self.answers.lock().unwrap().pop_front().expect("exhausted"),
                retry_after: None,
            })
        }
    }

    fn canned(answers: impl Into<VecDeque<Value>>) -> Canned {
        Canned {
            answers: Mutex::new(answers.into()),
            urls: Mutex::default(),
        }
    }

    fn time(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn filter(tab: WorkTab, teacher: bool) -> String {
        tab.filter(
            teacher,
            time("2026-03-01T10:00:00Z"),
            time("2026-02-28T23:00:00Z"),
        )
        .replace(STATUS, "S")
    }

    #[test]
    fn each_tab_asks_for_what_teams_asks_for() {
        assert_eq!(
            filter(WorkTab::Upcoming, true),
            "( ( status eq S'assigned' and isCompleted eq false ) or ( status ne S'assigned' and status ne S'draft' and status ne S'pending' and status ne S'inactive' ) ) and dueDateTime ge 2026-02-28T23:00:00.000Z"
        );
        assert_eq!(
            filter(WorkTab::ReadyToGrade, true),
            "status eq S'assigned' and isCompleted eq false and anySubmittedState eq true"
        );
        assert_eq!(
            filter(WorkTab::PastDue, true),
            "status eq S'assigned' and isCompleted eq false and dueDateTime le 2026-03-01T10:00:00.000Z and allTurnedIn eq false"
        );
        assert!(filter(WorkTab::PastDue, false).ends_with("le 2026-03-01T10:00:00.000Z"));
        assert_eq!(
            filter(WorkTab::Completed, false),
            filter(WorkTab::Returned, true)
        );
        assert_eq!(filter(WorkTab::Drafts, true), "status eq S'draft'");
    }

    #[test]
    fn a_class_has_its_own_list() {
        let now = time("2026-03-01T10:00:00Z");
        let url = work_url(WorkTab::Drafts, true, Some("class/1"), now);
        assert!(url.starts_with(&format!(
            "{BASE_URL}/classes/class%2F1/assignments?$filter=status%20eq%20"
        )));
        let decoded = percent_decode_str(&url).decode_utf8().unwrap().into_owned();
        assert!(decoded.ends_with("&$top=20&$orderby=createdDateTime desc"));
        assert!(
            work_url(WorkTab::Drafts, true, None, now).starts_with(&format!("{BASE_URL}/me/work?"))
        );
    }

    #[tokio::test]
    async fn class_work_without_a_web_url_opens_the_exact_assignment() {
        let service = canned([json!({"value": [{"id": "a&b"}]})]);
        let work = Assignments::with_transport(&service)
            .work(WorkTab::Upcoming, false, Some("c"))
            .await
            .unwrap();
        let link = work[0].teams_link().unwrap();
        let (_, encoded) = link.split_once("?context=").unwrap();
        assert!(!encoded.contains('&'));
        let context: Value =
            serde_json::from_slice(&percent_decode_str(encoded).collect::<Vec<_>>()).unwrap();
        let target: Value = serde_json::from_str(context["subEntityId"].as_str().unwrap()).unwrap();
        assert_eq!(target["config"]["classes"][0]["id"], "c");
        assert_eq!(target["config"]["classes"][0]["assignmentIds"][0], "a&b");
    }

    #[tokio::test]
    async fn further_pages_come_from_the_service_only() {
        let next = format!("{BASE_URL}/me/work?$skiptoken=2");
        let service = canned([
            json!({"value": [{"displayName": "Essay", "classId": "c", "dueDateTime": "2026-03-01T10:00:00+02:00",
                "instructions": {"contentType": "html", "content": "<p>Read</p>"}}], "@odata.nextLink": next}),
            json!({"value": [{"displayName": null}, {"dueDateTime": "soon"}], "@odata.nextLink": "https://elsewhere.example/api"}),
        ]);
        let work = Assignments::with_transport(&service)
            .work(WorkTab::Upcoming, false, None)
            .await
            .unwrap();
        assert_eq!(work.len(), 2);
        assert_eq!(work[0].due_date_time, Some(time("2026-03-01T08:00:00Z")));
        let urls = service.urls.lock().unwrap();
        assert_eq!(urls.len(), 2);
        assert_eq!(urls[1], next);
    }

    #[tokio::test]
    async fn attachment_registration_does_not_turn_in_work() {
        let own = json!({"id":"s","recipient":{"userId":"me"},"status":"working"});
        let folder = json!({"odataid":"https://graph.microsoft.com/v1.0/drives/d/items/f"});
        let service = canned([
            json!({"displayName":"Quiz"}),
            json!({"value":[{"id":"other","recipient":{"userId":"other"},"status":"working"},own]}),
            own.clone(),
            json!({"resourcesFolder":folder}),
            json!({"resource":{"displayName":"Essay.pdf"}}),
            json!({"id":"s","recipient":{"userId":"me"},"status":"working","resourcesFolder":folder}),
            json!({"id":"s","recipient":{"userId":"me"},"status":"submitted"}),
        ]);
        let api = Assignments::with_transport(&service);
        let item = serde_json::from_value(json!({"id":"a","classId":"c"})).unwrap();
        let detail = api.detail(&item, Some("me")).await.unwrap();
        assert_eq!(
            api.folder(&detail, "me").await.unwrap(),
            ("d".into(), "f".into())
        );
        let attached = api
            .attach(&detail, "me", "Essay.pdf", "d", "i")
            .await
            .unwrap();
        assert_eq!(attached.resource.display_name, "Essay.pdf");
        assert_eq!(
            api.folder(&detail, "me").await.unwrap(),
            ("d".into(), "f".into())
        );
        {
            let urls = service.urls.lock().unwrap();
            assert!(urls[3].ends_with("/submissions/s/setUpResourcesFolder"));
            assert!(urls[4].ends_with("/submissions/s/resources"));
            assert!(urls.iter().all(|url| !url.contains("/submit?")));
        }
        assert_eq!(
            api.turn_in(&detail, "me").await.unwrap().status,
            "submitted"
        );
        assert!(
            service
                .urls
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .contains("/submissions/s/submit?")
        );
    }

    #[tokio::test]
    async fn classes_say_who_teaches() {
        let service = canned([json!({"value": [
            {"id": "a", "name": "Biology", "role": "teacher", "status": "active"},
            {"id": "b", "name": "Art", "role": "student"},
            {"id": "c"},
        ]})]);
        let classes = Assignments::with_transport(&service)
            .classes()
            .await
            .unwrap();
        let teaches: Vec<bool> = classes.iter().map(Class::is_teacher).collect();
        assert_eq!(teaches, [true, false, false]);
    }
}
