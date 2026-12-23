//! Class work as the Teams Assignments app lists it: a teacher sees Upcoming, Ready to grade,
//! Past due, Returned and Drafts, a student Upcoming, Past due and Completed. The app bar page
//! shows every class, a class channel's Assignments tab one.

mod detail;
use chrono::Local;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use teams_core::{Assignment, AssignmentDetail, WorkTab};

use crate::app_state::{AppEvent, AppState, AssignmentError};
use crate::backend::ConnectionState;
use crate::i18n::{tr, tr_with};
use crate::{format, runtime, theme};

/// The panel inside a class channel, and the tab row of the app bar page, which is the main
/// island itself.
pub const ASSIGNMENTS_TAB_TAG: &str = "shell/islands/main/assignments";
const HEADER_HEIGHT: f32 = 60.;
const PAGE_PADDING: f32 = 20.;
const INDICATOR_HEIGHT: f32 = 3.;

const TEACHER_TABS: [WorkTab; 5] = [
    WorkTab::Upcoming,
    WorkTab::ReadyToGrade,
    WorkTab::PastDue,
    WorkTab::Returned,
    WorkTab::Drafts,
];
const STUDENT_TABS: [WorkTab; 3] = [WorkTab::Upcoming, WorkTab::PastDue, WorkTab::Completed];

fn tabs(teacher: bool) -> &'static [WorkTab] {
    if teacher {
        &TEACHER_TABS
    } else {
        &STUDENT_TABS
    }
}

fn key(tab: WorkTab) -> &'static str {
    match tab {
        WorkTab::Upcoming => "upcoming",
        WorkTab::ReadyToGrade => "ready_to_grade",
        WorkTab::PastDue => "past_due",
        WorkTab::Returned => "returned",
        WorkTab::Drafts => "drafts",
        WorkTab::Completed => "completed",
    }
}

fn instructions(item: &Assignment) -> Option<String> {
    let instructions = item.instructions.as_ref()?;
    let content = instructions.content.as_deref()?;
    let html = instructions
        .content_type
        .as_deref()
        .is_some_and(|kind| kind.eq_ignore_ascii_case("html"));
    let text = if html {
        teams_core::preview_text(content)
    } else {
        Some(content.to_owned())
    };
    text.filter(|text| !text.is_empty())
}

type WorkResult = Result<Vec<Assignment>, AssignmentError>;
const FRESH: Duration = Duration::from_secs(120);
/// How far down the open list details are read ahead.
const READ_AHEAD: usize = 40;
/// The class and assignment ids of one assignment.
type DetailKey = (String, String);

fn detail_key(item: &Assignment) -> Option<DetailKey> {
    Some((item.class_id.clone()?, item.id.clone()?))
}

#[derive(Default)]
struct Cache {
    generation: u64,
    pending: HashSet<WorkTab>,
    entries: HashMap<WorkTab, (Instant, WorkResult)>,
    /// Why the last refresh of a list still shown failed.
    refused: HashMap<WorkTab, AssignmentError>,
    details: HashMap<DetailKey, AssignmentDetail>,
    attempted: HashMap<DetailKey, Instant>,
    prefetching: HashSet<DetailKey>,
    failures: usize,
}

impl Cache {
    fn reset(&mut self) {
        self.generation += 1;
        self.pending.clear();
        self.entries.clear();
        self.refused.clear();
        self.details.clear();
        self.attempted.clear();
        self.prefetching.clear();
        self.failures = 0;
    }

    /// Warm the first screen of each loaded tab before the rest of the selected list, which
    /// waits until the page is `open`.
    fn prefetch(
        &mut self,
        selected: WorkTab,
        teacher: bool,
        open: bool,
    ) -> Option<(DetailKey, Assignment)> {
        if self.prefetching.len() >= 2 || self.failures >= 3 {
            return None;
        }
        let first = std::iter::once(selected)
            .chain(tabs(teacher).iter().copied().filter(|tab| *tab != selected))
            .map(|tab| (tab, 6));
        for (tab, limit) in first.chain(open.then_some((selected, READ_AHEAD))) {
            let Some((listed_at, Ok(work))) = self.entries.get(&tab) else {
                continue;
            };
            for item in work.iter().take(limit) {
                let Some(key) = detail_key(item) else {
                    continue;
                };
                // Age attempts against a fixed list snapshot. A slow queue must not
                // start over just because its first requests are two minutes old.
                if self.prefetching.contains(&key)
                    || self
                        .attempted
                        .get(&key)
                        .is_some_and(|at| listed_at.saturating_duration_since(*at) < FRESH)
                {
                    continue;
                }
                self.prefetching.insert(key.clone());
                self.attempted.insert(key.clone(), Instant::now());
                return Some((key, item.clone()));
            }
        }
        None
    }

    fn begin(&mut self, tab: WorkTab, force: bool) -> bool {
        if self.pending.contains(&tab) {
            return false;
        }
        if !force
            && self
                .entries
                .get(&tab)
                .is_some_and(|(at, result)| result.is_ok() && at.elapsed() < FRESH)
        {
            return false;
        }
        if self
            .entries
            .get(&tab)
            .is_some_and(|(_, result)| result.is_err())
        {
            self.entries.remove(&tab);
        }
        self.pending.insert(tab)
    }

    fn finish(&mut self, generation: u64, tab: WorkTab, result: WorkResult) -> bool {
        if self.generation != generation {
            return false;
        }
        self.pending.remove(&tab);
        match result {
            // A failed refresh leaves the list on screen, with the reason above it.
            Err(reason) if matches!(self.entries.get(&tab), Some((_, Ok(_)))) => {
                self.refused.insert(tab, reason);
            }
            result => {
                self.refused.remove(&tab);
                self.entries.insert(tab, (Instant::now(), result));
            }
        }
        true
    }
}

pub struct AssignmentsPanel {
    state: Entity<AppState>,
    class_id: Option<String>,
    tab: WorkTab,
    teacher: bool,
    cache: Cache,
    active: bool,
    global: bool,
    engine: std::sync::Weak<crate::backend::Engine>,
    detail: Option<Entity<detail::DetailView>>,
    /// Views still uploading or turning in, also after the user left them.
    writing: HashMap<DetailKey, WeakEntity<detail::DetailView>>,
    _observations: [Subscription; 2],
}

impl AssignmentsPanel {
    pub fn new(state: Entity<AppState>, global: bool, cx: &mut Context<Self>) -> Self {
        let observation = cx.observe(&state, |this, _, cx| {
            this.sync(cx);
            if this.active {
                cx.notify();
            }
        });
        let events = cx.subscribe(&state, |this, _, event, cx| match event {
            AppEvent::Status => this.sync(cx),
            AppEvent::Assignments => {
                this.cache.reset();
                this.sync(cx);
            }
            AppEvent::SignedIn => this.signed_in(cx),
            _ => {}
        });
        let panel = cx.weak_entity();
        cx.defer(move |cx| {
            panel.update(cx, |this, cx| this.sync(cx)).ok();
        });
        Self {
            state,
            global,
            class_id: None,
            tab: WorkTab::default(),
            teacher: false,
            active: false,
            cache: Cache::default(),
            engine: Default::default(),
            detail: None,
            writing: HashMap::new(),
            _observations: [observation, events],
        }
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        if state.mode.demo {
            return;
        }
        let online = state.connection == ConnectionState::Online;
        let engine = match &state.engine {
            Some(engine) if online && state.assignments_available() => Arc::downgrade(engine),
            // A lost connection comes back to the same work: keep what is on screen.
            Some(_) if !online && state.connection != ConnectionState::LoginRequired => return,
            _ => Default::default(),
        };
        let teacher = state.teaches(self.class_id.as_deref());
        let warm = self.global && state.has_classes();
        if !self.engine.ptr_eq(&engine) || teacher != self.teacher {
            self.engine = engine;
            self.teacher = teacher;
            self.cache.reset();
            self.detail = None;
            if !tabs(teacher).contains(&self.tab) {
                self.tab = WorkTab::Upcoming;
            }
        }
        if (self.active || warm) && self.cache.entries.is_empty() && self.cache.pending.is_empty() {
            self.load(self.tab, false, cx);
        }
    }

    /// Loads again what failed, now that the session works.
    fn signed_in(&mut self, cx: &mut Context<Self>) {
        self.cache.failures = 0;
        self.cache.entries.retain(|_, (_, result)| result.is_ok());
        if !self.cache.entries.contains_key(&self.tab) || self.cache.refused.contains_key(&self.tab)
        {
            self.load(self.tab, true, cx);
        }
        if let Some(detail) = &self.detail {
            detail.update(cx, |detail, cx| detail.signed_in(cx));
        }
    }

    pub fn open(&mut self, class_id: Option<String>, cx: &mut Context<Self>) {
        if self.class_id != class_id {
            self.cache.reset();
            self.tab = WorkTab::default();
        }
        self.class_id = class_id;
        self.active = true;
        self.cache.failures = 0;
        self.sync(cx);
        self.load(self.tab, false, cx);
    }

    pub fn clear(&mut self) {
        self.active = false;
        self.detail = None;
        if !self.global {
            self.cache.reset();
        }
    }

    fn load(&mut self, tab: WorkTab, force: bool, cx: &mut Context<Self>) {
        cx.notify();
        if self.state.read(cx).mode.demo {
            self.teacher = true;
            self.cache.finish(
                self.cache.generation,
                tab,
                Ok(crate::demo::demo_assignments(tab)),
            );
            return;
        }
        let Some(engine) = self.engine.upgrade() else {
            return;
        };
        if !self.cache.begin(tab, force) {
            self.prefetch(cx);
            return;
        }
        let generation = self.cache.generation;
        let (teacher, class_id) = (self.teacher, self.class_id.clone());
        let request =
            runtime::spawn(
                async move { engine.class_work(tab, teacher, class_id.as_deref()).await },
            );
        cx.spawn(async move |this, cx| {
            let result = match request.await {
                Ok(Ok(work)) => Ok(work),
                Ok(Err(error)) => Err(AppState::assignment_error("work", &error)),
                Err(_) => Err(AssignmentError::Failed),
            };
            this.update(cx, |this, cx| {
                let success = result.is_ok();
                if !this.cache.finish(generation, tab, result) {
                    return;
                }
                if this.tab == tab && this.active {
                    cx.notify();
                }
                if success {
                    this.prefetch(cx);
                }
                // Warm one more tab at a time. A click can jump the queue.
                if success
                    && this.cache.pending.is_empty()
                    && (this.active || this.global)
                    && let Some(&next) = tabs(teacher)
                        .iter()
                        .find(|t| !this.cache.entries.contains_key(t))
                {
                    this.load(next, false, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Reads the details of the listed work ahead, so that a click shows them at once.
    fn prefetch(&mut self, cx: &mut Context<Self>) {
        if !self.active && !self.global {
            return;
        }
        let Some(engine) = self.engine.upgrade() else {
            return;
        };
        while let Some((key, item)) = self.cache.prefetch(self.tab, self.teacher, self.active) {
            let generation = self.cache.generation;
            let teacher = self.state.read(cx).teaches(item.class_id.as_deref());
            let engine = engine.clone();
            let request =
                runtime::spawn(async move { engine.assignment_detail(&item, teacher).await });
            cx.spawn(async move |this, cx| {
                let answer = request.await;
                this.update(cx, |this, cx| {
                    if this.cache.generation != generation {
                        return;
                    }
                    if this.cache.prefetching.remove(&key) {
                        let detail = answer.ok().and_then(Result::ok);
                        if let Some(view) = &this.detail {
                            view.update(cx, |view, cx| {
                                view.receive_preload(&key, detail.as_ref(), cx)
                            });
                        }
                        if let Some(detail) = detail {
                            this.cache.failures = 0;
                            this.cache.details.insert(key, detail);
                        } else {
                            this.cache.failures += 1;
                        }
                    }
                    this.prefetch(cx);
                })
                .ok();
            })
            .detach();
        }
    }

    fn tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tabs = tabs(self.teacher).iter().map(|&tab| {
            let selected = tab == self.tab;
            div()
                .id(SharedString::from(format!("assignments-tab-{}", key(tab))))
                .relative()
                .h_full()
                .flex()
                .flex_none()
                .items_center()
                .cursor_pointer()
                .text_color(if selected {
                    theme::text_strong()
                } else {
                    theme::text_soft()
                })
                .when(selected, |label| label.font_weight(FontWeight::SEMIBOLD))
                .when(!selected, |label| {
                    label.hover(|label| label.text_color(theme::text()))
                })
                .child(tr(&format!("assignments.tab.{}", key(tab))))
                .when(selected, |label| {
                    label.child(
                        div()
                            .absolute()
                            .bottom_0()
                            .left_0()
                            .right_0()
                            .h(px(INDICATOR_HEIGHT))
                            .rounded_full()
                            .bg(theme::accent()),
                    )
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    let force = this.tab == tab;
                    this.tab = tab;
                    this.load(tab, force, cx);
                }))
        });
        h_flex().h_full().gap(px(22.)).children(tabs)
    }

    fn card(&self, index: usize, item: &Assignment, cx: &mut Context<Self>) -> Stateful<Div> {
        let due = item.due_date_time.map(|time| {
            let local = time.with_timezone(&Local);
            tr_with(
                "assignments.due",
                &[
                    ("date", &format::date_label(local.date_naive())),
                    ("time", &format::clock_label(&local)),
                ],
            )
        });
        // A channel tab shows one class, so only the page names it.
        let class_name = self
            .class_id
            .is_none()
            .then_some(item.class_id.as_deref())
            .flatten()
            .and_then(|class| self.state.read(cx).class_name(class))
            .map(str::to_owned);
        let selected = item.clone();
        v_flex()
            .flex_shrink_0()
            .gap(px(6.))
            .p(px(16.))
            .rounded_lg()
            .bg(theme::surface_raised())
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::text_strong())
                    .child(item.display_name.clone().unwrap_or_default()),
            )
            .when_some(class_name, |card, name| {
                card.child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::text_soft())
                        .child(name),
                )
            })
            .when_some(due, |card, due| {
                card.child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::text_muted())
                        .child(due),
                )
            })
            .when_some(instructions(item), |card, text| {
                card.child(div().pt(px(4.)).text_color(theme::text()).child(text))
            })
            .id(("assignment", index))
            .debug_selector(move || format!("assignment-card-{index}").into())
            .cursor_pointer()
            .hover(|row| row.bg(theme::row_hover()))
            .on_click(cx.listener(move |this, _, _, cx| {
                let state = this.state.clone();
                let parent = cx.weak_entity();
                let key = detail_key(&selected);
                let pending = key
                    .as_ref()
                    .is_some_and(|k| this.cache.prefetching.contains(k));
                let cached = key
                    .as_ref()
                    .and_then(|k| this.cache.details.get(k))
                    .cloned();
                let writing = key
                    .as_ref()
                    .and_then(|k| this.writing.get(k))
                    .and_then(WeakEntity::upgrade)
                    .filter(|view| view.read(cx).busy());
                if let Some(view) = writing {
                    this.detail = Some(view);
                    cx.notify();
                    return;
                }
                if let Some(key) = key {
                    this.cache.attempted.insert(key, Instant::now());
                }
                this.detail = Some(cx.new(|cx| {
                    detail::DetailView::new(parent, state, selected.clone(), cached, pending, cx)
                }));
                cx.notify();
            }))
    }

    fn empty(&self, heading: String, detail: Option<AnyElement>) -> AnyElement {
        v_flex()
            .pt(px(96.))
            .gap(px(10.))
            .items_center()
            .text_center()
            .child(
                div()
                    .text_size(px(16.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::text_strong())
                    .child(heading),
            )
            .children(detail)
            .into_any_element()
    }

    fn body(&self, cx: &mut Context<Self>) -> AnyElement {
        match self.cache.entries.get(&self.tab).map(|(_, result)| result) {
            None if self.engine.upgrade().is_none() => self.empty(
                tr(match self.state.read(cx).connection {
                    ConnectionState::LoginRequired => "auth.email_prompt.title",
                    ConnectionState::Online | ConnectionState::Connecting => "assignments.loading",
                    _ => "auth.banner.offline",
                }),
                None,
            ),
            None => self.empty(tr("assignments.loading"), None),
            Some(Err(reason)) => {
                let actions = self.recovery(*reason, cx);
                self.empty(tr(reason.text()), Some(actions.into_any_element()))
            }
            Some(Ok(work)) => {
                if work.is_empty() && !self.cache.refused.contains_key(&self.tab) {
                    let hint = self.class_id.is_none().then(|| {
                        div()
                            .max_w(px(460.))
                            .text_color(theme::text())
                            .child(tr("assignments.empty.hint"))
                            .into_any_element()
                    });
                    return self.empty(tr(&format!("assignments.empty.{}", key(self.tab))), hint);
                }
                let refused = self.cache.refused.get(&self.tab).map(|&reason| {
                    h_flex()
                        .gap(px(12.))
                        .child(tr(reason.text()))
                        .child(self.recovery(reason, cx))
                });
                v_flex()
                    .gap(px(12.))
                    .children(refused)
                    .children(
                        work.iter()
                            .enumerate()
                            .map(|(index, item)| self.card(index, item, cx)),
                    )
                    .into_any_element()
            }
        }
    }

    fn recovery(&self, reason: AssignmentError, cx: &mut Context<Self>) -> Div {
        let browser = self
            .state
            .read(cx)
            .browser
            .clone()
            .filter(|_| reason == AssignmentError::SignIn);
        h_flex()
            .gap(px(8.))
            .when_some(browser, |row, browser| {
                row.child(
                    Button::new("assignments-sign-in")
                        .label(tr("auth.sign_in"))
                        .on_click(move |_, _, _| {
                            browser.sign_in_for(teams_core::ASSIGNMENTS_RESOURCE)
                        }),
                )
            })
            .child(
                Button::new("retry-assignments")
                    .ghost()
                    .label(tr("common.retry"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.update(cx, |state, cx| state.refresh_classes(cx));
                        this.load(this.tab, true, cx);
                    })),
            )
    }
}

impl Render for AssignmentsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = self.class_id.is_none();
        if let Some(detail) = &self.detail {
            return v_flex()
                .size_full()
                .min_w_0()
                .bg(theme::surface())
                .rounded(px(10.))
                .overflow_hidden()
                .child(detail.clone());
        }
        let tag = if page {
            "shell/islands/main"
        } else {
            ASSIGNMENTS_TAB_TAG
        };
        v_flex()
            .debug_selector(move || tag.into())
            .size_full()
            .min_w_0()
            .when(page, |panel| {
                panel
                    .rounded(px(10.))
                    .bg(theme::surface())
                    .overflow_hidden()
            })
            .child(
                h_flex()
                    .when(page, |header| {
                        header.debug_selector(|| ASSIGNMENTS_TAB_TAG.into())
                    })
                    .h(px(HEADER_HEIGHT))
                    .flex_none()
                    .px(px(PAGE_PADDING))
                    .child(self.tabs(cx)),
            )
            .child(div().w_full().h(px(1.)).flex_none().bg(theme::border()))
            .child(
                v_flex()
                    .id("assignments-list")
                    .flex_1()
                    .min_h_0()
                    .px(px(PAGE_PADDING))
                    .py(px(16.))
                    .overflow_y_scrollbar()
                    .child(self.body(cx)),
            )
    }
}

#[cfg(test)]
mod tests {
    use teams_core::{Assignment, Instructions};

    use super::{AssignmentError, Cache, FRESH, WorkTab, instructions};

    #[test]
    fn preloads_are_reused_but_never_cross_classes() {
        let mut cache = Cache::default();
        let tab = WorkTab::Upcoming;
        assert!(cache.begin(tab, false));
        assert!(!cache.begin(tab, false));
        assert!(cache.finish(0, tab, Ok(vec![])));
        assert!(!cache.begin(tab, false));
        cache.entries.get_mut(&tab).unwrap().0 -= FRESH;
        assert!(cache.begin(tab, false));
        cache.reset();
        assert!(!cache.finish(0, tab, Ok(vec![])));
        assert!(cache.entries.is_empty());
        assert!(cache.begin(tab, false));
        assert!(cache.finish(1, tab, Err(AssignmentError::Failed)));
        assert!(cache.begin(tab, false));
    }

    #[test]
    fn a_failed_refresh_keeps_the_list() {
        let mut cache = Cache::default();
        let tab = WorkTab::Upcoming;
        cache.finish(0, tab, Ok(vec![item(None, "", "")]));
        assert!(cache.begin(tab, true));
        cache.finish(0, tab, Err(AssignmentError::Failed));
        assert_eq!(cache.entries[&tab].1.as_ref().unwrap().len(), 1);
        assert_eq!(cache.refused.get(&tab), Some(&AssignmentError::Failed));
        assert!(cache.begin(tab, true));
        cache.finish(0, tab, Ok(vec![]));
        assert!(cache.refused.is_empty());
    }

    #[test]
    fn preload_prioritizes_visible_cards_and_bounds_concurrency() {
        let mut cache = Cache::default();
        let tab = WorkTab::Upcoming;
        let work = |id: &str| Assignment {
            id: Some(id.to_owned()),
            class_id: Some("c".to_owned()),
            ..item(None, "", "")
        };
        cache.finish(
            0,
            tab,
            Ok(["a", "b", "c", "d", "e", "f", "g"].map(work).to_vec()),
        );
        cache.finish(0, WorkTab::PastDue, Ok(vec![work("a"), work("late")]));
        let (a, _) = cache.prefetch(tab, false, true).unwrap();
        let (b, _) = cache.prefetch(tab, false, true).unwrap();
        assert_eq!(a.1, "a");
        assert_eq!(b.1, "b");
        assert!(cache.prefetch(tab, false, true).is_none());
        for expected in ["c", "d", "e", "f", "late", "g"] {
            cache.prefetching.clear();
            assert_eq!(cache.prefetch(tab, false, true).unwrap().0.1, expected);
        }
        cache.prefetching.clear();
        cache.attempted.remove(&("c".to_owned(), "g".to_owned()));
        assert!(cache.prefetch(tab, false, false).is_none());
        assert!(cache.prefetch(tab, false, true).is_some());
        cache.prefetching.clear();
        assert!(cache.prefetch(tab, false, true).is_none());
        let listed_at = cache.entries[&tab].0;
        *cache.attempted.get_mut(&a).unwrap() = listed_at - FRESH;
        assert_eq!(cache.prefetch(tab, false, true).unwrap().0, a);
        cache.reset();
        assert!(cache.prefetching.is_empty() && cache.attempted.is_empty());
    }

    fn item(kind: Option<&str>, content: &str, url: &str) -> Assignment {
        Assignment {
            id: None,
            class_id: None,
            display_name: None,
            due_date_time: None,
            instructions: Some(Instructions {
                content_type: kind.map(str::to_owned),
                content: Some(content.to_owned()),
            }),
            web_url: Some(url.to_owned()),
        }
    }

    #[test]
    fn instructions_keep_literal_text_and_decode_html() {
        let text = "<p>A &amp; B</p>";
        assert_eq!(
            instructions(&item(Some("html"), text, "")).as_deref(),
            Some("A & B")
        );
        assert_eq!(
            instructions(&item(Some("text"), text, "")).as_deref(),
            Some(text)
        );
        assert_eq!(instructions(&item(Some("text"), "", "")), None);
    }

    #[test]
    fn only_teams_links_open() {
        let link = "https://teams.microsoft.com/l/entity/app/classroom";
        assert_eq!(item(None, "", link).teams_link().as_deref(), Some(link));
        let other = "https://teams.microsoft.com.example.org/l";
        assert_eq!(item(None, "", other).teams_link(), None);
    }
}
