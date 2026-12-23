use super::*;
use crate::views::attachment_tray::{display_name, read_attachment};
use crate::views::widgets::icon;
use chrono::Utc;
use gpui_kit::assets::IconName;
use teams_core::{AssignmentAttachment, AssignmentDetail, AssignmentResource};

pub(super) struct DetailView {
    parent: WeakEntity<AssignmentsPanel>,
    state: Entity<AppState>,
    item: Assignment,
    detail: Option<AssignmentDetail>,
    error: Option<DetailError>,
    busy: bool,
    /// The last read failed, so Retry reads again.
    unread: bool,
    /// Counts changes to the work, so that an older read does not undo them.
    revision: u64,
}

enum DetailError {
    SignIn,
    Message(String),
}

impl DetailError {
    fn service(operation: &str, error: &teams_core::Error) -> Self {
        match AppState::assignment_error(operation, error) {
            AssignmentError::SignIn => Self::SignIn,
            reason => Self::Message(tr(reason.text())),
        }
    }
}

impl DetailView {
    pub(super) fn new(
        parent: WeakEntity<AssignmentsPanel>,
        state: Entity<AppState>,
        item: Assignment,
        cached: Option<AssignmentDetail>,
        pending: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        if !pending {
            let view = cx.weak_entity();
            cx.defer(move |cx| {
                view.update(cx, |this, cx| this.load(cx)).ok();
            });
        }
        Self {
            parent,
            state,
            item,
            detail: cached,
            error: None,
            busy: false,
            unread: false,
            revision: 0,
        }
    }

    /// Reads again what the missing session refused. A refused upload or turn-in waits for the
    /// user, who may have changed their mind.
    pub(super) fn signed_in(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.error, Some(DetailError::SignIn)) {
            return;
        }
        if self.unread || self.detail.is_none() {
            self.load(cx);
        } else {
            self.error = None;
            cx.notify();
        }
    }

    pub(super) fn receive_preload(
        &mut self,
        key: &DetailKey,
        detail: Option<&AssignmentDetail>,
        cx: &mut Context<Self>,
    ) {
        if self.revision != 0 || detail_key(&self.item).as_ref() != Some(key) {
            return;
        }
        if let Some(detail) = detail {
            self.detail = Some(detail.clone());
            cx.notify();
        } else {
            // A failed background request gets one foreground retry with error reporting.
            self.load(cx);
        }
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        self.unread = false;
        cx.notify();
        let state = self.state.read(cx);
        if state.mode.demo {
            self.detail = Some(crate::demo::demo_assignment_detail(self.item.clone()));
            return;
        }
        let Some(engine) = state.engine.clone() else {
            self.error = Some(DetailError::Message(tr("auth.banner.offline")));
            return;
        };
        let item = self.item.clone();
        let revision = self.revision;
        let teacher = state.teaches(item.class_id.as_deref());
        let request = runtime::spawn(async move { engine.assignment_detail(&item, teacher).await });
        cx.spawn(async move |this, cx| {
            let answer = request.await;
            this.update(cx, |this, cx| {
                if this.revision != revision {
                    return;
                }
                match answer {
                    Ok(Ok(detail)) => {
                        this.detail = Some(detail);
                        this.remember(cx);
                    }
                    Ok(Err(error)) => {
                        this.unread = true;
                        this.error = Some(DetailError::service("detail", &error));
                    }
                    Err(_) => this.error = Some(DetailError::Message(tr("assignments.failed"))),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn remember(&self, cx: &mut Context<Self>) {
        let (Some(key), Some(detail)) = (detail_key(&self.item), &self.detail) else {
            return;
        };
        self.parent
            .update(cx, |parent, _| {
                // Discard a read started before an upload changed the submission.
                parent.cache.prefetching.remove(&key);
                parent.cache.attempted.insert(key.clone(), Instant::now());
                parent.cache.details.insert(key, detail.clone());
            })
            .ok();
    }

    pub(super) fn busy(&self) -> bool {
        self.busy
    }

    /// Lets the list bring this view back while it writes, instead of a new one that knows
    /// nothing of the write.
    fn start_writing(&mut self, cx: &mut Context<Self>) {
        self.busy = true;
        self.unread = false;
        self.error = None;
        cx.notify();
        let Some(key) = detail_key(&self.item) else {
            return;
        };
        let view = cx.weak_entity();
        self.parent
            .update(cx, |parent, _| {
                parent.writing.retain(|_, view| view.upgrade().is_some());
                parent.writing.insert(key, view);
            })
            .ok();
    }

    fn editable(&self) -> bool {
        !self.busy && self.detail.as_ref().is_some_and(|d| d.editable(Utc::now()))
    }

    fn open_resource(&mut self, resource: AssignmentResource, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let state = self.state.read(cx);
        if state.mode.demo {
            return;
        }
        let Some(engine) = state.engine.clone() else {
            self.error = Some(DetailError::Message(tr("auth.banner.offline")));
            cx.notify();
            return;
        };
        self.busy = true;
        self.error = None;
        cx.notify();
        let web_file = resource.resource.sharepoint_link();
        let is_onenote = resource.resource.is_onenote()
            || app_base::nox::is_onenote_file_name(&resource.resource.display_name);
        let title = resource.resource.display_name.clone();
        let request = runtime::spawn(async move {
            use crate::downloads::{PartFile, downloads_directory};
            let web_link = resource.resource.sharepoint_link();
            let target = engine.assignment_attachment(&resource).await?;
            let name = resource.resource.display_name;
            if let AssignmentAttachment::Link { web, client } = target {
                return Ok::<_, teams_core::Error>(Opened::Link(web, client));
            }
            let mut part = PartFile::create_at(&downloads_directory().join("assignment"), None)?;
            let write = |bytes: &[u8]| part.write(bytes);
            let downloaded = match target {
                AssignmentAttachment::Drive { drive_id, item_id } => {
                    let file = teams_core::LibraryFile {
                        drive_id,
                        item_id,
                        name,
                        size: 0,
                        cached_url: None,
                    };
                    engine.download_library_file(&file, write, |_| {}).await?
                }
                AssignmentAttachment::Shares(link) => {
                    engine.download_file(&link, write, |_| {}).await?
                }
                AssignmentAttachment::Link { .. } => unreachable!(),
            };
            let path = part.finish_unique_as(&downloaded.name, web_link.as_deref())?;
            Ok(Opened::Local(path))
        });
        cx.spawn(async move |this, cx| {
            let result = request.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(Ok(Opened::Local(path))) => {
                        if crate::downloads::opens_in_default_app(&path) {
                            cx.open_with_system(&path);
                        } else {
                            crate::downloads::reveal_in_file_manager(&path);
                        }
                    }
                    Ok(Ok(Opened::Link(web, client))) => {
                        let opens_in_nox = (client.is_some() || web.is_some())
                            && (is_onenote
                                || client
                                    .as_deref()
                                    .is_some_and(app_base::nox::is_onenote_url)
                                || web.as_deref().is_some_and(app_base::nox::is_onenote_url));
                        if opens_in_nox
                            && app_base::nox::open_onenote(
                                cx,
                                &app_base::nox::OneNoteTarget {
                                    url: client.as_deref().or(web.as_deref()),
                                    web_url: client.as_deref().and(web.as_deref()),
                                    title: Some(&title),
                                    ..Default::default()
                                },
                            )
                        {
                            // Opened directly inside Nox.
                        } else if let Some(link) = client
                            .filter(|u| {
                                app_base::open_link::has_url_handler(u)
                                    && app_base::open_link::is_openable_url(u)
                            })
                            .or(web)
                            .or_else(|| this.item.teams_link())
                        {
                            app_base::open_link::open_url_direct(cx, &link);
                        } else {
                            this.error = Some(DetailError::Message(tr("assignments.failed")));
                        }
                    }
                    Ok(Err(err)) => {
                        let reason = AppState::assignment_error("attachment", &err);
                        let is_sharepoint_file = web_file.is_some();
                        let web = web_file.or_else(|| this.item.teams_link());
                        match (reason, web) {
                            // The app may not read it, the browser (or Nox) can.
                            (AssignmentError::NotGranted, Some(url)) => {
                                if is_sharepoint_file
                                    && (is_onenote || app_base::nox::is_onenote_url(&url))
                                    && app_base::nox::open_onenote(
                                        cx,
                                        &app_base::nox::OneNoteTarget {
                                            url: Some(&url),
                                            title: Some(&title),
                                            ..Default::default()
                                        },
                                    )
                                {
                                    // Opened directly inside Nox.
                                } else {
                                    app_base::open_link::open_url_direct(cx, &url);
                                }
                            }
                            (AssignmentError::SignIn, _) => this.error = Some(DetailError::SignIn),
                            _ => this.error = Some(DetailError::Message(tr(reason.text()))),
                        }
                    }
                    Err(_) => this.error = Some(DetailError::Message(tr("assignments.failed"))),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn attach(&mut self, cx: &mut Context<Self>) {
        if !self.editable() || self.state.read(cx).mode.read_only {
            return;
        }
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = picker.await else {
                return;
            };
            this.update(cx, |this, cx| this.attach_paths(paths, cx))
                .ok();
        })
        .detach();
    }

    fn attach_paths(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() || !self.editable() || self.state.read(cx).mode.read_only {
            return;
        }
        let Some(detail) = self.detail.clone() else {
            return;
        };
        let state = self.state.read(cx);
        let engine = state.engine.clone();
        let demo = state.mode.demo;
        if !demo && engine.is_none() {
            self.error = Some(DetailError::Message(tr("auth.banner.offline")));
            cx.notify();
            return;
        }
        self.start_writing(cx);
        // Held until every file is up: leaving the page must not drop the rest.
        let view = cx.entity();
        cx.spawn(async move |this, cx| {
            let _view = view;
            for path in paths {
                let name = display_name(&path);
                let file = cx
                    .background_executor()
                    .spawn(async move { read_attachment(&path) })
                    .await;
                let result = match file {
                    Err(reason) => Err(DetailError::Message(reason)),
                    Ok(_) if demo => Ok(serde_json::from_value(
                        serde_json::json!({"resource":{"displayName":name}}),
                    )
                    .unwrap()),
                    Ok(file) => {
                        let Some(engine) = engine.clone() else {
                            break;
                        };
                        let detail = detail.clone();
                        match runtime::spawn(async move {
                            engine
                                .attach_assignment_file(&detail, &name, &file.bytes)
                                .await
                        })
                        .await
                        {
                            Ok(Ok(resource)) => Ok(resource),
                            Ok(Err(error))
                                if matches!(
                                    DetailError::service("upload", &error),
                                    DetailError::SignIn
                                ) =>
                            {
                                Err(DetailError::SignIn)
                            }
                            _ => Err(DetailError::Message(tr("attachments.upload_failed"))),
                        }
                    }
                };
                if this
                    .update(cx, |this, cx| {
                        cx.notify();
                        match result {
                            Ok(resource) => {
                                this.revision += 1;
                                if let Some(submission) =
                                    this.detail.as_mut().and_then(|d| d.submission.as_mut())
                                {
                                    submission.resources.push(resource);
                                }
                                this.remember(cx);
                                true
                            }
                            Err(error) => {
                                this.error = Some(error);
                                false
                            }
                        }
                    })
                    .ok()
                    != Some(true)
                {
                    break;
                }
            }
            this.update(cx, |this, cx| {
                this.busy = false;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn turn_in(&mut self, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        if !self.editable() || state.mode.read_only {
            return;
        }
        let Some(detail) = self.detail.clone() else {
            return;
        };
        if state.mode.demo {
            if let Some(work) = self.detail.as_mut().and_then(|d| d.submission.as_mut()) {
                work.status = "submitted".into();
            }
            cx.notify();
            return;
        }
        let Some(engine) = state.engine.clone() else {
            return;
        };
        self.start_writing(cx);
        let view = cx.entity();
        let request = runtime::spawn(async move { engine.turn_in_assignment(&detail).await });
        cx.spawn(async move |this, cx| {
            let _view = view;
            let answer = request.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match answer {
                    Ok(Ok(work)) => {
                        this.revision += 1;
                        if let Some(detail) = &mut this.detail {
                            detail.submission = Some(work);
                        }
                        // The page and a class tab each list this work.
                        this.state
                            .update(cx, |_, cx| cx.emit(AppEvent::Assignments));
                    }
                    Ok(Err(error)) => {
                        this.error = Some(match DetailError::service("turn in", &error) {
                            DetailError::SignIn => DetailError::SignIn,
                            _ => DetailError::Message(tr("assignments.turn_in_failed")),
                        })
                    }
                    Err(_) => {
                        this.error = Some(DetailError::Message(tr("assignments.turn_in_failed")))
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn toolbar(&self, cx: &mut Context<Self>) -> Div {
        let parent = self.parent.clone();
        let status = self
            .detail
            .as_ref()
            .and_then(|d| d.submission.as_ref())
            .and_then(|work| match work.status.as_str() {
                "submitted" => Some("assignments.submitted"),
                "returned" => Some("assignments.tab.returned"),
                "working" | "reassigned" => Some("assignments.missing"),
                _ => None,
            });
        let late = self
            .detail
            .as_ref()
            .and_then(|d| d.due())
            .is_some_and(|due| due < Utc::now());
        h_flex()
            .w_full()
            .gap(px(14.))
            .flex_wrap()
            .child(
                Button::new("assignment-back")
                    .debug_selector(|| "assignment-back".into())
                    .ghost()
                    .icon(IconName::ChevronLeft)
                    .label(tr("conversation.details.back"))
                    .on_click(move |_, _, cx| {
                        parent
                            .update(cx, |parent, cx| {
                                parent.detail = None;
                                cx.notify();
                            })
                            .ok();
                    }),
            )
            .child(div().flex_1())
            .when_some(status, |row, key| {
                row.child(div().text_size(px(13.)).italic().child(tr(key)))
            })
            .when(
                self.editable() && !self.state.read(cx).mode.read_only,
                |row| {
                    row.child(
                        Button::new("assignment-turn-in")
                            .debug_selector(|| "assignment-turn-in".into())
                            .primary()
                            .label(tr(if late {
                                "assignments.turn_in_late"
                            } else {
                                "assignments.turn_in"
                            }))
                            .on_click(cx.listener(|this, _, _, cx| this.turn_in(cx))),
                    )
                },
            )
    }
}

fn label(key: &str) -> Div {
    div()
        .font_weight(FontWeight::SEMIBOLD)
        .text_size(px(13.))
        .child(tr(key))
}

enum Opened {
    Local(std::path::PathBuf),
    Link(Option<String>, Option<String>),
}

fn resource_icon(resource: &AssignmentResource) -> impl IntoElement {
    let file = &resource.resource;
    let path = if file.is_onenote() {
        SharedString::from("symbols/onenote.svg")
    } else {
        app_ui_kit::assets::file_icon_path(
            &file.display_name,
            file.file_url.is_none() && file.link.is_some(),
        )
    };
    img(path).size(px(30.)).flex_none()
}

fn file_row(
    index: usize,
    resource: &AssignmentResource,
    cx: &Context<DetailView>,
) -> impl IntoElement {
    let file = &resource.resource;
    h_flex()
        .id(("assignment-file", index))
        .debug_selector(move || format!("assignment-file-{index}").into())
        .gap(px(10.))
        .min_h(px(44.))
        .px(px(14.))
        .rounded_md()
        .bg(theme::surface_raised())
        .child(resource_icon(resource))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .child(file.display_name.clone()),
        )
        .when(file.has_target(), |row| {
            let resource = resource.clone();
            row.cursor_pointer()
                .hover(|row| row.bg(theme::row_hover()))
                .child(icon(IconName::ExternalLink, 15., theme::text_muted()))
                .on_click(
                    cx.listener(move |this, _, _, cx| this.open_resource(resource.clone(), cx)),
                )
        })
}

impl Render for DetailView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let details = self.detail.as_ref();
        let item = details.map_or(&self.item, |d| &d.item);
        let due = details
            .and_then(|d| d.due())
            .or(item.due_date_time)
            .map(|time| {
                let local = time.with_timezone(&Local);
                tr_with(
                    "assignments.due",
                    &[
                        ("date", &format::date_label(local.date_naive())),
                        ("time", &format::clock_label(&local)),
                    ],
                )
            });
        let text = item.instructions.as_ref().and_then(|i| {
            let source = i.content.as_deref()?;
            if i.content_type
                .as_deref()
                .is_some_and(|kind| kind.eq_ignore_ascii_case("html"))
            {
                Some(teams_core::Draft::from_spans(&teams_core::html_to_spans(source)).plain_text())
            } else {
                Some(source.to_owned())
            }
        });
        let points = details
            .and_then(|d| d.grading.as_ref())
            .and_then(|g| g.get("maxPoints"))
            .and_then(|p| p.as_f64())
            .map(|n| n.to_string())
            .unwrap_or_else(|| tr("assignments.no_points"));
        let work = details.and_then(|d| d.submission.as_ref());
        let content = v_flex()
            .flex_1()
            .min_w_0()
            .max_w(px(880.))
            .gap(px(10.))
            .child(
                div()
                    .text_size(px(26.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(item.display_name.clone().unwrap_or_default()),
            )
            .when_some(due, |col, text| {
                col.child(div().text_color(theme::text_muted()).child(text))
            })
            .when_some(text, |col, text| {
                col.child(label("assignments.instructions").mt(px(14.)))
                    .child(div().line_height(px(23.)).child(text))
            })
            .when_some(details, |col, d| {
                col.children(
                    d.resources
                        .iter()
                        .enumerate()
                        .map(|(i, f)| file_row(i, f, cx)),
                )
            })
            .when_some(work, |col, work| {
                col.child(label("assignments.my_work").mt(px(32.)))
                    .children(
                        work.resources
                            .iter()
                            .enumerate()
                            .map(|(i, f)| file_row(i + details.unwrap().resources.len(), f, cx)),
                    )
            })
            .when(
                self.editable() && !self.state.read(cx).mode.read_only,
                |col| {
                    col.child(
                        h_flex().child(
                            Button::new("attach-work")
                                .debug_selector(|| "attach-work".into())
                                .ghost()
                                .icon(IconName::Paperclip)
                                .label(tr("assignments.attach"))
                                .on_click(cx.listener(|this, _, _, cx| this.attach(cx))),
                        ),
                    )
                },
            )
            .when(
                self.busy || (details.is_none() && self.error.is_none()),
                |col| col.child(tr("assignments.loading")),
            )
            .when_some(self.error.as_ref(), |col, error| {
                let col = match error {
                    DetailError::Message(message) => col.child(message.clone()),
                    DetailError::SignIn => col.child(tr("auth.email_prompt.title")).when_some(
                        self.state.read(cx).browser.clone(),
                        |col, browser| {
                            col.child(
                                h_flex().child(
                                    Button::new("assignment-detail-sign-in")
                                        .label(tr("auth.sign_in"))
                                        .on_click(move |_, _, _| {
                                            browser.sign_in_for(teams_core::ASSIGNMENTS_RESOURCE)
                                        }),
                                ),
                            )
                        },
                    ),
                };
                col.when(details.is_none() || self.unread, |col| {
                    col.child(
                        Button::new("retry-assignment")
                            .label(tr("common.retry"))
                            .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
                    )
                })
            })
            .when_some(self.item.teams_link(), |col, url| {
                col.child(
                    h_flex().child(
                        Button::new("assignment-web")
                            .ghost()
                            .label(tr("assignments.open"))
                            .on_click(move |_, _, cx| app_base::open_link::open_url(cx, &url)),
                    ),
                )
            });
        v_flex()
            .relative()
            .size_full()
            .p(px(28.))
            .gap(px(36.))
            .child(self.toolbar(cx))
            .child(
                div()
                    .id("assignment-detail-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(h_flex().items_start().gap(px(36.)).child(content).when(
                        details.is_some(),
                        |row| {
                            row.child(
                                v_flex()
                                    .gap(px(6.))
                                    .child(label("assignments.points"))
                                    .child(points),
                            )
                        },
                    )),
            )
            .when(
                self.editable() && !self.state.read(cx).mode.read_only,
                |root| {
                    root.child(
                        div()
                            .id("assignment-drop")
                            .absolute()
                            .inset_0()
                            .opacity(0.)
                            .bg(theme::drop_background())
                            .drag_over::<ExternalPaths>(|style, _, _, _| style.opacity(1.))
                            .on_drop(cx.listener(|this, files: &ExternalPaths, _, cx| {
                                this.attach_paths(files.paths().to_vec(), cx);
                            }))
                            .child(
                                v_flex()
                                    .absolute()
                                    .inset(px(12.))
                                    .rounded(px(12.))
                                    .bg(theme::selection())
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        h_flex()
                                            .gap(px(10.))
                                            .px(px(20.))
                                            .py(px(14.))
                                            .rounded_lg()
                                            .bg(theme::surface_raised())
                                            .child(icon(
                                                IconName::Paperclip,
                                                20.,
                                                theme::accent_text(),
                                            ))
                                            .child(tr_with(
                                                "conversation.drop.attach_to",
                                                &[("title", &tr("assignments.my_work"))],
                                            )),
                                    ),
                            ),
                    )
                },
            )
    }
}
