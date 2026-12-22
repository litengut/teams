use super::*;
use serde_json::{Value, json};
use session::Method;

use super::WorkFile;
#[derive(Clone, Debug, Deserialize)]
pub struct Resource {
    pub resource: WorkFile,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Recipient {
    /// Missing on group work.
    #[serde(default)]
    user_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct Folder {
    odataid: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Submission {
    id: String,
    recipient: Recipient,
    pub status: String,
    resources_folder: Option<Folder>,
    #[serde(default, deserialize_with = "readable")]
    pub resources: Vec<Resource>,
    extended_due_date_time: Option<DateTime<Utc>>,
    student_group_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssignmentDetail {
    #[serde(flatten)]
    pub item: Assignment,
    pub grading: Option<Value>,
    #[serde(default, deserialize_with = "readable")]
    pub resources: Vec<Resource>,
    close_date_time: Option<DateTime<Utc>>,
    allow_late_submissions: Option<bool>,
    #[serde(skip)]
    pub submission: Option<Submission>,
}

pub(super) fn segment(id: &str) -> Result<String> {
    if matches!(id, "" | "." | "..") {
        return Err(Error::UnexpectedAnswer(
            "missing assignment identifier".into(),
        ));
    }
    Ok(utf8_percent_encode(id, NON_ALPHANUMERIC).to_string())
}

impl Submission {
    fn belongs_to(&self, user: &str) -> bool {
        self.recipient
            .user_id
            .as_deref()
            .is_some_and(|id| id.eq_ignore_ascii_case(user))
    }
}

impl Assignment {
    fn path(&self) -> Result<String> {
        Ok(format!(
            "{BASE_URL}/classes/{}/assignments/{}",
            segment(self.class_id.as_deref().unwrap_or_default())?,
            segment(self.id.as_deref().unwrap_or_default())?
        ))
    }
}

impl AssignmentDetail {
    pub fn due(&self) -> Option<DateTime<Utc>> {
        self.submission
            .as_ref()
            .and_then(|s| s.extended_due_date_time)
            .or(self.item.due_date_time)
    }

    pub fn editable(&self, now: DateTime<Utc>) -> bool {
        self.submission.as_ref().is_some_and(|s| {
            matches!(s.status.as_str(), "working" | "reassigned") && s.student_group_id.is_none()
        }) && self.close_date_time.is_none_or(|close| now < close)
            && (self.due().is_none_or(|due| now <= due)
                || self.allow_late_submissions == Some(true))
    }

    fn target(&self, user: &str) -> Result<String> {
        let submission = self
            .submission
            .as_ref()
            .filter(|s| !user.is_empty() && s.belongs_to(user) && self.editable(Utc::now()))
            .ok_or(Error::AccessDenied)?;
        Ok(format!(
            "{}/submissions/{}",
            self.item.path()?,
            segment(&submission.id)?
        ))
    }
}

fn drive_folder(url: &str) -> Result<(String, String)> {
    let bad = || Error::UnexpectedAnswer("invalid submission folder".into());
    // Ids arrive percent-encoded and are encoded again for the upload.
    url::Url::parse(url)
        .ok()
        .filter(|url| url.scheme() == "https" && !url.path().ends_with("/content"))
        .and_then(|url| super::attachment::drive_item(&url))
        .ok_or_else(bad)
}

fn file_body(name: &str, drive: &str, item: &str) -> Value {
    let kind = match name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .as_deref()
    {
        Some("doc" | "docx") => "Word",
        Some("xls" | "xlsx") => "Excel",
        Some("ppt" | "pptx") => "PowerPoint",
        _ => "File",
    };
    json!({"resource":{"displayName":name,"@odata.type":format!("#microsoft.education.assignments.api.education{kind}Resource"),"file":{"odataid":format!("https://graph.microsoft.com/v1.0/drives/{drive}/items/{item}")}}})
}

impl<T: CsaTransport> Assignments<T> {
    pub async fn detail(
        &self,
        item: &Assignment,
        student: Option<&str>,
    ) -> Result<AssignmentDetail> {
        let path = item.path()?;
        let mut detail: AssignmentDetail = self
            .send(Request::get(format!("{path}?$expand=resources")))
            .await?;
        detail.item.id = item.id.clone();
        detail.item.class_id = item.class_id.clone();
        if let Some(user) = student {
            let url = format!(
                "{path}/submissions?$expand=resources($expand=dependentResources),submittedResources($expand=dependentResources)&$top=1000"
            );
            let submissions: Page<Submission> = self.send(Request::get(url)).await?;
            detail.submission = submissions.value.into_iter().find(|s| s.belongs_to(user));
        }
        Ok(detail)
    }

    pub async fn folder(&self, detail: &AssignmentDetail, user: &str) -> Result<(String, String)> {
        let path = detail.target(user)?;
        // A previous file in the same picker may have created the folder.
        // Recheck the submission before putting bytes into its drive.
        let current: Submission = self.send(Request::get(&path)).await?;
        let mut fresh = detail.clone();
        fresh.submission = Some(current);
        if fresh.target(user)? != path {
            return Err(Error::AccessDenied);
        }
        if let Some(folder) = fresh.submission.and_then(|s| s.resources_folder) {
            return drive_folder(&folder.odataid);
        }
        let answer: Value = self
            .send(Request::with_body(
                Method::Post,
                format!("{path}/setUpResourcesFolder"),
                json!({}),
            ))
            .await?;
        drive_folder(
            answer
                .pointer("/resourcesFolder/odataid")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )
    }

    pub async fn attach(
        &self,
        detail: &AssignmentDetail,
        user: &str,
        name: &str,
        drive: &str,
        item: &str,
    ) -> Result<Resource> {
        let path = detail.target(user)?;
        let answer = self
            .send(Request::with_body(
                Method::Post,
                format!("{path}/resources"),
                file_body(name, drive, item),
            ))
            .await;
        let Err(error) = answer else {
            return answer;
        };
        // A lost answer says nothing about the write: look before calling it failed.
        self.submission(&path)
            .await
            .ok()
            .and_then(|work| {
                work.resources
                    .into_iter()
                    .find(|file| file.resource.is_drive_item(item))
            })
            .ok_or(error)
    }

    pub async fn turn_in(&self, detail: &AssignmentDetail, user: &str) -> Result<Submission> {
        let path = detail.target(user)?;
        let mut request = Request::get(format!(
            "{path}/submit?$expand=resources($expand=dependentResources),submittedResources($expand=dependentResources),outcomes"
        ));
        request.method = Method::Post;
        let answer = self.send(request).await;
        let Err(error) = answer else {
            return answer;
        };
        // A lost answer says nothing about the write: look before calling it failed.
        self.submission(&path)
            .await
            .ok()
            .filter(|work| work.status == "submitted")
            .ok_or(error)
    }

    async fn submission(&self, path: &str) -> Result<Submission> {
        self.send(Request::get(format!(
            "{path}?$expand=resources($expand=dependentResources)"
        )))
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_own_open_individual_work_is_writable() {
        let mut detail: AssignmentDetail =
            serde_json::from_value(json!({"id":"a","classId":"c"})).unwrap();
        detail.submission = Some(
            serde_json::from_value(
                json!({"id":"s","recipient":{"userId":"me"},"status":"working"}),
            )
            .unwrap(),
        );
        assert!(detail.target("other").is_err());
        assert!(
            detail
                .target("me")
                .unwrap()
                .ends_with("/assignments/a/submissions/s")
        );
        detail.close_date_time = Some(Utc::now());
        assert!(detail.target("me").is_err());
        detail.close_date_time = None;
        detail.submission.as_mut().unwrap().status = "submitted".into();
        assert!(detail.target("me").is_err());
    }
    #[test]
    fn only_submission_drive_items_and_expected_resource_types() {
        assert_eq!(
            drive_folder("https://graph.microsoft.com/v1.0/drives/d/items/i").unwrap(),
            ("d".into(), "i".into())
        );
        assert_eq!(
            drive_folder("https://graph.microsoft.com/v1.0/drives/b%21abc/items/i").unwrap(),
            ("b!abc".into(), "i".into())
        );
        assert!(drive_folder("https://elsewhere.example/drives/d/items/i").is_err());
        assert!(drive_folder("https://graph.microsoft.com/v1.0/drives/d/items/i/content").is_err());
        assert_eq!(
            file_body("Essay.DOCX", "d", "i")["resource"]["@odata.type"],
            "#microsoft.education.assignments.api.educationWordResource"
        );
    }

    #[test]
    fn one_odd_file_or_group_does_not_hide_the_submission() {
        let page: Page<Submission> = serde_json::from_value(json!({"value":[
            {"id":"g","recipient":{},"status":"working","resources":null},
            {"id":"s","recipient":{"userId":"me"},"status":"working","resources":[
                {"resource":{"displayName":null,"link":"https://example.org"}},{"resource":7}]},
            {"unexpected":true}
        ]}))
        .unwrap();
        assert_eq!(page.value.len(), 2);
        assert!(!page.value[0].belongs_to("me") && page.value[1].belongs_to("me"));
        assert_eq!(page.value[1].resources.len(), 1);
        assert!(
            serde_json::from_value::<Page<Submission>>(json!({"value":[{"unexpected":true}]}))
                .is_err()
        );
    }

    struct Lossy(std::sync::Mutex<Vec<(u16, Value)>>);
    impl CsaTransport for &Lossy {
        async fn send(&self, _: Request) -> Result<session::ApiResponse> {
            let (status, body) = self.0.lock().unwrap().remove(0);
            Ok(session::ApiResponse {
                status,
                body,
                retry_after: None,
            })
        }
    }

    #[tokio::test]
    async fn a_lost_answer_is_checked_before_the_write_counts_as_failed() {
        let work = |status: &str, files: Value| json!({"id":"s","recipient":{"userId":"me"},"status":status,"resources":files});
        let mut detail: AssignmentDetail =
            serde_json::from_value(json!({"id":"a","classId":"c"})).unwrap();
        detail.submission = Some(serde_json::from_value(work("working", json!([]))).unwrap());
        let file = json!({"resource":{"displayName":"a.txt","file":{"odataid":"https://graph.microsoft.com/v1.0/drives/d/items/i"}}});
        let lossy = Lossy(std::sync::Mutex::new(vec![
            (504, json!({})),
            (200, work("submitted", json!([]))),
            (504, json!({})),
            (200, work("working", json!([]))),
            (504, json!({})),
            (200, work("working", json!([file]))),
        ]));
        let service = Assignments::with_transport(&lossy);
        assert_eq!(
            service.turn_in(&detail, "me").await.unwrap().status,
            "submitted"
        );
        assert!(service.turn_in(&detail, "me").await.is_err());
        let attached = service.attach(&detail, "me", "a.txt", "d", "i").await;
        assert_eq!(attached.unwrap().resource.display_name, "a.txt");
    }
}
