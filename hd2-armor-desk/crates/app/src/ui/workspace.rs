//! The main window: two armor cards, a searchable catalog, presets and the save
//! transaction controls.
//!
//! Threading contract:
//! * the view owns no I/O state — everything lives in [`AppState`];
//! * background work is spawned on the entity's context and results are applied
//!   through [`WorkspaceView::apply_background`], which re-checks the generation;
//! * `window.spawn` is used when a dialog needs the window for notifications.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::legal::{self, NOTICE_INTRO, NOTICE_RESPONSIBILITY, NOTICE_SAVE_RISK, NOTICE_TITLE};
use crate::update::{
    self, ReleaseInfo, UpdateCheck, UpdateState, CURRENT_RELEASE_TAG, RELEASES_PAGE_URL,
};
use gpui_kit::base::{Disableable as _, StyledExt as _};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogAction, DialogFooter};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::Root;
use gpui_kit::component::WindowExt as _;
use gpui_kit::{
    div, list, prelude::FluentBuilder as _, px, relative, rgb, App, AppContext as _, ClipboardItem,
    Context, Div, Entity, InteractiveElement as _, IntoElement, ListAlignment, ListState,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window,
};
use loadout_domain::{HumanReadableDiff, ItemRef, ItemType, SlotIntent, Snapshot};

use super::state::{
    apply_import, format_bytes, list_backups, player_usable, preset_from_draft, slot_accepts,
    slot_rejection, spawn_commit, spawn_copy, spawn_discover, spawn_import_catalog,
    spawn_open_save, spawn_prepare, spawn_restore, spawn_watch, AppState, BackgroundResult,
    CandidateRow, CommitMode, StatusLine, TargetSlot,
};

const BG: u32 = 0x08151D;
const CARD_BG: u32 = 0x10212A;
const CARD_BORDER: u32 = 0x30434C;
const TEXT: u32 = 0xF1F3EE;
const MUTED: u32 = 0xA5B4B9;
const ACCENT: u32 = 0xFFE710;
const ACCENT_DIM: u32 = 0x34371B;
const DANGER: u32 = 0xF06B67;
const DANGER_DIM: u32 = 0x321B1E;
const OK: u32 = 0x65D49A;
const INFO: u32 = 0x74BED0;
const LENGTH_COMPATIBILITY_NOTICE: &str = "存档长度异常。保存时会保留原长度，游戏可能无法读取修改后的存档。";

type LegalAcknowledgementWriter = fn() -> std::io::Result<()>;

fn legal_notice_section(
    number: &'static str,
    heading: &'static str,
    text: &'static str,
    accent: u32,
) -> Div {
    div()
        .flex()
        .items_start()
        .gap_3()
        .p_4()
        .rounded_md()
        .border_1()
        .border_color(rgb(CARD_BORDER))
        .bg(rgb(CARD_BG))
        .child(
            div()
                .w(px(30.0))
                .h(px(30.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .bg(rgb(accent))
                .text_color(rgb(BG))
                .text_sm()
                .font_semibold()
                .child(number),
        )
        .child(
            div()
                .flex_1()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .text_color(rgb(TEXT))
                        .child(heading),
                )
                .child(div().text_sm().text_color(rgb(MUTED)).child(text)),
        )
}

#[derive(PartialEq)]
enum BrowserRow {
    Group {
        tags: Vec<String>,
        count: usize,
        description: Option<String>,
    },
    Item {
        kind: ItemType,
        id: u32,
        show_description: bool,
    },
}

impl BrowserRow {
    fn rows(
        items: Vec<&loadout_domain::Item>,
        grouped: bool,
        expanded: &std::collections::BTreeSet<Vec<String>>,
    ) -> Vec<Self> {
        let row = |item: &loadout_domain::Item, show_description| Self::Item {
            kind: item.item_type,
            id: item.id_u32,
            show_description,
        };
        if !grouped {
            return items.into_iter().map(|item| row(item, true)).collect();
        }
        let mut groups = std::collections::BTreeMap::new();
        for item in items {
            let mut tags: Vec<_> = item
                .metadata
                .display_tags()
                .into_iter()
                .map(str::to_owned)
                .collect();
            tags.sort();
            groups.entry(tags).or_insert_with(Vec::new).push(item);
        }
        let mut rows = Vec::new();
        for (tags, members) in groups {
            let description = members[0]
                .metadata
                .passive_description
                .as_ref()
                .filter(|text| {
                    members
                        .iter()
                        .all(|m| m.metadata.passive_description.as_ref() == Some(text))
                })
                .cloned();
            let show_description = description.is_none();
            let open = expanded.contains(&tags);
            rows.push(Self::Group {
                tags,
                count: members.len(),
                description,
            });
            if open {
                rows.extend(members.into_iter().map(|item| row(item, show_description)));
            }
        }
        rows
    }
}

#[derive(Clone, Copy, PartialEq)]
enum PresetEdit {
    Rename,
    Overwrite,
    Delete,
    Pin,
}

impl PresetEdit {
    fn apply(self, state: &mut AppState, id: &str, name: &str) -> Result<(), String> {
        let mut store = state.presets.clone();
        let mut preset = store.get(id).cloned().ok_or("预设不存在")?;
        match self {
            Self::Pin => store.move_to_top(id),
            Self::Delete => {
                store.remove(id);
            }
            Self::Rename | Self::Overwrite => {
                if self == Self::Rename {
                    preset.name = name.trim().to_owned();
                } else {
                    let current =
                        preset_from_draft(state, &preset.name, id).ok_or("请先选择装备")?;
                    preset.head = current.head;
                    preset.body = current.body;
                }
                preset.updated_at = local_io::now_stamp();
                store.upsert(preset)?;
            }
        }
        state.save_presets(store)
    }
}

// Panel values in rating, speed, stamina regeneration order. See docs/ARMOR_DATA.md.
fn armor_stats(key: &str) -> Option<[i32; 3]> {
    static STATS: std::sync::OnceLock<std::collections::HashMap<String, [i32; 3]>> =
        std::sync::OnceLock::new();
    STATS
        .get_or_init(|| {
            serde_json::from_str(include_str!("../../assets/armor_stats.json"))
                .expect("内置护甲属性表格式错误")
        })
        .get(key)
        .copied()
}

fn passive_labels<'a>(tags: impl IntoIterator<Item = &'a str>) -> String {
    tags.into_iter()
        .map(loadout_domain::catalog::passive_name)
        .collect::<Vec<_>>()
        .join(" · ")
}

const RECOMMENDATIONS: &[(&str, &str, u32, u32)] = &[
    (
        "生存容错",
        "尝试兼顾致命伤容错和针剂续航",
        0xB513FD54,
        0x1C6C05FA,
    ),
    (
        "爆破压枪",
        "兼顾投掷物、蹲姿压枪和爆炸抗性",
        0x26BF31FE,
        0xD3461392,
    ),
    ("潜行跑图", "在侦察之外补充护甲评级", 0x1D60FC90, 0x1D20D6EE),
    ("火场重装", "尝试应对火焰和爆炸威胁", 0x223A3B4B, 0xD3461392),
];

pub struct WorkspaceView {
    artwork: super::artwork::Artwork,
    state: Entity<AppState>,
    search_input: Entity<InputState>,
    qq_feedback: Option<gpui_kit::Task<()>>,
    preset_name_input: Entity<InputState>,
    browser_list: ListState,
    browser_entries: Vec<BrowserRow>,
    grouped: bool,
    expanded: std::collections::BTreeSet<Vec<String>>,
    browser_width: gpui_kit::Pixels,
    show_tools: bool,
    show_presets: bool,
    show_recommended: bool,
    managing_preset: Option<String>,
    _subscriptions: Vec<Subscription>,
    legal_acknowledgement_required: bool,
    pending_initial_path: Option<PathBuf>,
}

#[derive(Clone)]
struct CommitRequest {
    snapshot: Snapshot,
    diff: HumanReadableDiff,
    generation: u64,
}

fn begin_commit(
    state_entity: Entity<AppState>,
    request: CommitRequest,
    mode: CommitMode,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let generation = request.generation;
    let source = PathBuf::from(&request.snapshot.path);
    let snapshot = request.snapshot;
    let diff = request.diff;
    let task = state_entity.update(cx, |state, cx| {
        if state.save_in_flight || !state.can_write() || state.reader.generation().0 != generation {
            return None;
        }
        state.save_in_flight = true;
        state.status = StatusLine::info(match mode {
            CommitMode::Safe => "正在检查存档…".to_string(),
            CommitMode::ForceLatest => {
                "正在读取最新存档…".to_string()
            }
        });
        cx.notify();
        Some(spawn_prepare(source, snapshot, diff, generation, cx))
    });
    let Some(task) = task else {
        return false;
    };

    let state_for_commit = state_entity.clone();
    window
        .spawn(cx, async move |window_cx| {
            let message = match task.await {
                Ok(prepared) => {
                    let source = prepared.source_path.clone();
                    let commit_task = state_for_commit.update(window_cx, |state, cx| {
                        if state.reader.generation().0 != prepared.generation {
                            state.save_in_flight = false;
                            return None;
                        }
                        let backups = state.workspace.backups_dir();
                        state.status = StatusLine::info(match mode {
                            CommitMode::Safe => {
                                format!("正在保存：{}", source.display())
                            }
                            CommitMode::ForceLatest => format!(
                                "正在保存到最新存档：{}",
                                source.display()
                            ),
                        });
                        cx.notify();
                        Some(spawn_commit(prepared, backups, mode, cx))
                    });
                    match commit_task {
                        Some(commit_task) => match commit_task.await {
                            Ok(receipt) => {
                                let text = receipt.summary();
                                state_for_commit.update(window_cx, |state, _| {
                                    state.record_commit(generation, receipt);
                                });
                                text
                            }
                            Err(message) => {
                                state_for_commit.update(window_cx, |state, _| {
                                    state.save_in_flight = false;
                                    if state.reader.generation().0 == generation {
                                        state.status = StatusLine::error(message.clone());
                                    }
                                });
                                format!("保存失败：{message}")
                            }
                        },
                        None => "已切换存档，原存档未保存".to_string(),
                    }
                }
                Err(message) => {
                    state_for_commit.update(window_cx, |state, _| {
                        state.save_in_flight = false;
                        if state.reader.generation().0 == generation {
                            state.status = StatusLine::error(message.clone());
                        }
                    });
                    format!("无法生成存档：{message}")
                }
            };
            let _ = window_cx.update(|window, cx| {
                window.push_notification(Notification::new().message(message), cx)
            });
        })
        .detach();
    true
}

impl WorkspaceView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (acknowledged, registry_read_error) = match legal::is_acknowledged() {
            Ok(acknowledged) => (acknowledged, None),
            Err(error) => (false, Some(format!("无法读取当前用户的确认记录：{error}"))),
        };
        Self::new_with_legal_state(
            window,
            cx,
            acknowledged,
            legal::acknowledge,
            registry_read_error,
        )
    }

    /// Test seam for exercising the first-run modal without touching the user's registry.
    #[doc(hidden)]
    pub fn new_with_legal_acknowledgement(
        window: &mut Window,
        cx: &mut Context<Self>,
        acknowledged: bool,
        acknowledge: LegalAcknowledgementWriter,
    ) -> Self {
        Self::new_with_legal_state(window, cx, acknowledged, acknowledge, None)
    }

    fn new_with_legal_state(
        window: &mut Window,
        cx: &mut Context<Self>,
        acknowledged: bool,
        acknowledge: LegalAcknowledgementWriter,
        registry_read_error: Option<String>,
    ) -> Self {
        let state = cx.new(|_| AppState::new());
        let search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("搜索装备名称、被动或 ID"));
        let preset_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("预设名称，例如：双甲 · 蹂躏者"));

        let subscriptions = vec![
            cx.subscribe_in(
                &search_input,
                window,
                |view: &mut Self, _, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::Change) {
                        let query = view.search_input.read(cx).value().to_string();
                        view.state.update(cx, |state, cx| {
                            match state.target_slot {
                                TargetSlot::Head => state.head_query = query,
                                TargetSlot::Body => state.body_query = query,
                            }
                            cx.notify();
                        });
                    }
                },
            ),
            cx.observe(&state, |_, _, cx| cx.notify()),
        ];

        if !acknowledged {
            cx.defer_in(window, move |_, window, cx| {
                let view = cx.entity();
                Self::open_legal_risk_dialog(
                    view,
                    acknowledge,
                    registry_read_error.clone(),
                    window,
                    cx,
                );
            });
        }

        WorkspaceView {
            artwork: super::artwork::Artwork::index(state.read(cx).workspace.root()),
            state,
            search_input,
            qq_feedback: None,
            preset_name_input,
            browser_list: ListState::new(0, ListAlignment::Top, px(80.0)),
            browser_entries: Vec::new(),
            grouped: false,
            expanded: Default::default(),
            browser_width: px(0.0),
            show_tools: false,
            show_presets: false,
            show_recommended: false,
            managing_preset: None,
            legal_acknowledgement_required: !acknowledged,
            pending_initial_path: None,
            _subscriptions: subscriptions,
        }
    }

    /// The shared application state.
    ///
    /// Exposed so integration tests can assert what the UI actually did after a
    /// dispatched click; the view itself still owns every mutation.
    pub fn state(&self) -> &Entity<AppState> {
        &self.state
    }

    fn start_update_check(&mut self, cx: &mut Context<Self>) {
        let should_start = self.state.update(cx, |state, cx| {
            if state.update_state.is_busy() {
                return false;
            }
            state.update_state = UpdateState::Checking;
            state.status = StatusLine::info("正在检查更新…".to_string());
            cx.notify();
            true
        });
        if !should_start {
            return;
        }

        let task = cx.background_spawn(async move { update::check_for_update() });
        cx.spawn(async move |view, cx| {
            let result = task.await;
            let _ = view.update(cx, |view, cx| {
                view.state.update(cx, |state, cx| {
                    match result {
                        Ok(UpdateCheck::UpToDate(release)) => {
                            state.status =
                                StatusLine::info(format!("当前已是最新版本：{}", release.tag));
                            state.update_state = UpdateState::UpToDate(release);
                        }
                        Ok(UpdateCheck::Available(release)) => {
                            state.status = StatusLine::info(format!("发现新版本：{}", release.tag));
                            state.update_state = UpdateState::Available(release);
                        }
                        Err(message) => {
                            state.status = StatusLine::error(format!("检查更新失败：{message}"));
                            state.update_state = UpdateState::CheckFailed(message);
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    fn start_update_download(&mut self, release: ReleaseInfo, cx: &mut Context<Self>) {
        let should_start = self.state.update(cx, |state, cx| {
            if state.update_state.is_busy() {
                return false;
            }
            if state.save_in_flight || state.is_dirty() {
                state.status =
                    StatusLine::error("请先保存或撤销改动，再安装更新".to_string());
                cx.notify();
                return false;
            }
            state.status = StatusLine::info(format!("正在下载并校验 {}…", release.package.name));
            state.update_state = UpdateState::Downloading(release.clone(), 0);
            cx.notify();
            true
        });
        if !should_start {
            return;
        }

        let progress_bytes = Arc::new(AtomicU64::new(0));
        let download_finished = Arc::new(AtomicBool::new(false));
        let progress_for_download = Arc::clone(&progress_bytes);
        let finished_for_download = Arc::clone(&download_finished);
        let release_for_task = release.clone();
        let task = cx.background_spawn(async move {
            let result = update::download_release_with_progress(&release_for_task, |bytes| {
                progress_for_download.store(bytes, Ordering::Relaxed);
            });
            finished_for_download.store(true, Ordering::Release);
            result
        });
        cx.spawn(async move |view, cx| {
            loop {
                if download_finished.load(Ordering::Acquire) {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                let downloaded_bytes = progress_bytes.load(Ordering::Relaxed);
                let _ = view.update(cx, |view, cx| {
                    view.state.update(cx, |state, cx| {
                        if let UpdateState::Downloading(current, received) = &mut state.update_state
                        {
                            if current.tag == release.tag && *received != downloaded_bytes {
                                *received = downloaded_bytes;
                                cx.notify();
                            }
                        }
                    });
                });
            }

            let result = task.await;
            let _ = view.update(cx, |view, cx| {
                let receipt_to_install = view.state.update(cx, |state, cx| match result {
                    Ok(receipt) => {
                        let can_install = !state.save_in_flight && !state.is_dirty();
                        state.status = StatusLine::info(if can_install {
                            "下载完成，正在准备安装…".to_string()
                        } else {
                            "下载完成，请先保存或撤销改动".to_string()
                        });
                        state.update_state =
                            UpdateState::Downloaded(release.clone(), receipt.clone());
                        cx.notify();
                        can_install.then_some(receipt)
                    }
                    Err(message) => {
                        state.status = StatusLine::error(format!("下载更新失败：{message}"));
                        state.update_state = UpdateState::DownloadFailed(message);
                        cx.notify();
                        None
                    }
                });
                if let Some(receipt) = receipt_to_install {
                    view.start_update_install(release.clone(), receipt, cx);
                }
            });
        })
        .detach();
    }

    fn start_update_install(
        &mut self,
        release: ReleaseInfo,
        receipt: update::DownloadReceipt,
        cx: &mut Context<Self>,
    ) {
        let should_start = self.state.update(cx, |state, cx| {
            if state.save_in_flight || state.is_dirty() {
                state.status = StatusLine::error(
                    "下载完成，请先保存或撤销改动".to_string(),
                );
                cx.notify();
                return false;
            }
            let matches_download = matches!(
                &state.update_state,
                UpdateState::Downloaded(current, current_receipt)
                    if current.tag == release.tag && current_receipt.path == receipt.path
            );
            if !matches_download {
                return false;
            }
            state.status = StatusLine::info("正在安装更新，完成后将自动重启…".to_string());
            state.update_state = UpdateState::Installing(release.clone());
            cx.notify();
            true
        });
        if !should_start {
            return;
        }

        let release_for_task = release.clone();
        let task = cx.background_spawn(async move {
            update::launch_update_helper(&release_for_task, &receipt)
        });
        cx.spawn(async move |view, cx| match task.await {
            Ok(()) => std::process::exit(0),
            Err(message) => {
                let _ = view.update(cx, |view, cx| {
                    view.state.update(cx, |state, cx| {
                        state.status = StatusLine::error(format!("安装更新失败：{message}"));
                        state.update_state = UpdateState::InstallFailed(message);
                        cx.notify();
                    });
                });
            }
        })
        .detach();
    }

    fn open_releases_page(&mut self, cx: &mut Context<Self>) {
        if let Err(error) = open::that_detached(RELEASES_PAGE_URL) {
            self.state.update(cx, |state, cx| {
                state.status = StatusLine::error(format!("无法打开下载页面：{error}"));
                cx.notify();
            });
        }
    }

    // ---------------------------------------------------------------- opening

    /// Open a save from a chosen path.
    fn open_path(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let request = self.state.update(cx, |state, cx| {
            if state.save_in_flight {
                state.status =
                    StatusLine::error("请等保存或恢复完成后再切换存档".to_string());
                cx.notify();
                return None;
            }
            let previous_generation = state.reader.generation().0;
            match state.reader.open(&path) {
                Ok(identity) => {
                    let generation = state.reader.generation().0;
                    state.restore_target = None;
                    if generation != previous_generation && state.watching {
                        state.watching = false;
                        state.watch_task = None;
                    }
                    state.status = StatusLine::info(format!("正在读取 {}", path.display()));
                    cx.notify();
                    Some((generation, identity.canonical))
                }
                Err(error) => {
                    state.status = StatusLine::error(format!("无法打开存档：{error}"));
                    cx.notify();
                    None
                }
            }
        });
        let Some((generation, canonical_path)) = request else {
            return;
        };
        let task = self.state.update(cx, |_, cx| {
            spawn_open_save(path, canonical_path, generation, cx)
        });
        cx.spawn(async move |view, cx| {
            let result = task.await;
            view.update(cx, |view, cx| view.apply_background(result, cx))
                .ok();
        })
        .detach();
    }

    /// Open a save passed on the command line, once the view exists.
    ///
    /// `open_path` needs a `Context<Self>`, which is only available after the
    /// entity is constructed; the window builder calls this immediately after.
    pub fn open_initial_path(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.legal_acknowledgement_required {
            self.pending_initial_path = Some(path);
            return;
        }
        self.open_path(path, cx);
    }

    /// Start the read-only watcher.
    fn start_watching(&mut self, cx: &mut Context<Self>) {
        let generation = self.state.update(cx, |state, cx| {
            state.watching = true;
            cx.notify();
            state.reader.generation().0
        });
        let weak = self.state.downgrade();
        let task = self
            .state
            .update(cx, |_, cx| spawn_watch(&weak, generation, cx));
        self.state
            .update(cx, |state, _| state.watch_task = Some(task));
    }

    // ------------------------------------------------------- background results

    /// Apply one background result, dropping anything from a stale generation.
    fn apply_background(&mut self, result: BackgroundResult, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            match result {
                BackgroundResult::Opened {
                    generation,
                    snapshot,
                    path,
                } => {
                    if state.reader.generation().0 != generation {
                        return;
                    }
                    state.reader.seed_accepted(snapshot.sha256.clone());
                    state.last_disk_revision = Some(snapshot.sha256.clone());
                    state.draft = Some(loadout_domain::Draft::new((*snapshot).clone()));
                    state.snapshot = Some(*snapshot);
                    state.length_mismatch = None;
                    state.restore_target = state
                        .reader
                        .identity()
                        .map(|identity| identity.canonical.clone());
                    state.status = StatusLine::info(format!("已打开 {}", path.display()));
                    state.refresh_diff();
                }
                BackgroundResult::OpenFailed {
                    generation,
                    message,
                    length_mismatch,
                } => {
                    if state.reader.generation().0 != generation {
                        return;
                    }
                    state.length_mismatch = length_mismatch;
                    state.restore_target = if length_mismatch.is_some() {
                        state
                            .reader
                            .identity()
                            .map(|identity| identity.canonical.clone())
                    } else {
                        None
                    };
                    if length_mismatch.is_some() {
                        state.reader.revalidate_accepted();
                    }
                    state.status = StatusLine::error(if length_mismatch.is_some() {
                        format!("{message}；无法打开此版本，可查看诊断信息。")
                    } else {
                        message
                    });
                }
                BackgroundResult::ImportPreview(result) => match *result {
                    Ok(pending) => {
                        let count = pending.preview.items.len();
                        let issues = pending.preview.issues.len();
                        state.pending_import = Some(pending);
                        state.status = StatusLine::info(format!(
                            "装备目录：{count} 项可用，{issues} 条提示"
                        ));
                    }
                    Err(message) => state.status = StatusLine::error(message),
                },
                BackgroundResult::Candidates(rows) => {
                    if rows.is_empty() {
                        state.status = StatusLine::info(
                            "未找到 Steam 存档，请手动选择 testament_new.sav"
                                .to_string(),
                        );
                    } else {
                        state.status = StatusLine::info(format!("找到 {} 个存档", rows.len()));
                    }
                    state.candidates = rows;
                }
            }
            cx.notify();
        });
    }

    // ------------------------------------------------------------- selection

    /// Select an item into the active slot.
    fn select_item(&mut self, item_key: &str, cx: &mut Context<Self>) {
        let key = item_key.to_string();
        self.state.update(cx, |state, cx| {
            let Some(item) = state.catalog.get(&key).cloned() else {
                return;
            };
            let slot = state.target_slot;
            if !player_usable(&item) {
                state.status = StatusLine::error(format!(
                    "“{}”的装备类型未知，无法选择",
                    display_name(&item)
                ));
                cx.notify();
                return;
            }
            if !slot_accepts(slot, item.item_type) {
                state.status = StatusLine::error(slot_rejection(slot, item.item_type));
                cx.notify();
                return;
            }
            let item_ref = AppState::item_ref(&item);
            let label = format!("选择 {}", item_ref.label());
            let Some(draft) = state.draft.as_mut() else {
                state.status = StatusLine::error("请先打开存档".to_string());
                cx.notify();
                return;
            };
            match slot {
                TargetSlot::Head => draft.set_head(item_ref, label),
                TargetSlot::Body => {
                    if let Err(message) = draft.set_body(item_ref, label) {
                        state.status = StatusLine::error(message);
                        cx.notify();
                        return;
                    }
                }
            }
            state.status = StatusLine::info("已选择装备".to_string());
            state.refresh_diff();
            state.record_choice(key);
            cx.notify();
        });
    }
    /// Copy the current body-slot ID to the head as a body armor target.
    fn copy_body_id_to_head(&mut self, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            let Some(body_id) = state.current_body_id() else {
                state.status = StatusLine::error("没有可用的身体护甲".to_string());
                cx.notify();
                return;
            };
            let Some(draft) = state.draft.as_mut() else {
                state.status = StatusLine::error("请先打开存档".to_string());
                cx.notify();
                return;
            };

            let item = ItemRef {
                item_key: format!("{}:0x{body_id:08X}", ItemType::Armor.key_prefix()),
                id_u32: body_id,
                item_type: ItemType::Armor,
                label_snapshot: format!("身体护甲 · 0x{body_id:08X}"),
            };
            draft.set_head(item, format!("复制身体护甲 0x{body_id:08X} 到头部"));
            state.status =
                StatusLine::info(format!("头部已选用身体护甲 0x{body_id:08X}"));
            state.refresh_diff();
            cx.notify();
        });
    }

    /// Apply a preset onto the current snapshot.
    fn apply_preset(&mut self, preset_id: &str, cx: &mut Context<Self>) {
        if let Some(preset) = self.state.read(cx).presets.get(preset_id).cloned() {
            self.preview_preset(preset, cx);
        }
    }

    fn preview_preset(&mut self, preset: loadout_domain::LoadoutPreset, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            if !state.can_write()
                || state.save_in_flight
                || (state.body_locked() && preset.body.target_id().is_some())
            {
                state.status = StatusLine::error(if state.save_in_flight {
                    "正在保存，请稍候"
                } else if !state.can_write() {
                    "请先打开可编辑的存档"
                } else {
                    "请先解锁身体，再应用预设"
                });
                cx.notify();
                return;
            }
            let Some(draft) = state.draft.as_mut() else {
                state.status = StatusLine::error("请先打开存档".to_string());
                cx.notify();
                return;
            };
            let resolution = loadout_domain::resolve_preset(&preset, &state.catalog);
            if !resolution.is_applicable() {
                state.status = StatusLine::error(format!(
                    "未应用预设：{}",
                    resolution.warnings().join("；")
                ));
                cx.notify();
                return;
            }
            let warnings = resolution.warnings();
            draft.apply_intent(
                resolution.intent.clone(),
                format!("应用预设 {}", preset.name),
            );
            state.status = StatusLine::info(if warnings.is_empty() {
                format!("已应用预设“{}”", preset.name)
            } else {
                format!("已应用预设“{}”；{}", preset.name, warnings.join("；"))
            });
            state.refresh_diff();
            cx.notify();
        });
    }

    /// Apply the reviewed import.
    fn commit_pending_import(&mut self, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            let Some(pending) = state.pending_import.clone() else {
                return;
            };
            match apply_import(state, &pending) {
                Ok(added) => {
                    state.status = StatusLine::info(format!(
                        "已导入装备目录：新增 {added} 项，共 {} 项",
                        state.catalog.len()
                    ));
                    state.pending_import = None;
                }
                Err(message) => state.status = StatusLine::error(message),
            }
            cx.notify();
        });
        self.browser_list
            .reset_with_uniform_height(self.browser_entries.len(), px(92.0));
    }

    fn open_legal_risk_dialog(
        view: Entity<Self>,
        acknowledge: LegalAcknowledgementWriter,
        registry_read_error: Option<String>,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.open_dialog(cx, move |dialog, _, _| {
            let acknowledged_view = view.clone();
            let mut dialog = dialog
                .title(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .bg(rgb(DANGER_DIM))
                                .text_color(rgb(DANGER))
                                .text_xs()
                                .font_semibold()
                                .child("首次使用"),
                        )
                        .child(NOTICE_TITLE),
                )
                .width(px(760.0))
                .max_w(px(760.0))
                .margin_top(px(48.0))
                .close_button(false)
                .overlay_closable(false)
                .keyboard(false)
                .child(legal_notice_section("01", "非官方工具", NOTICE_INTRO, INFO))
                .child(legal_notice_section(
                    "02",
                    "存档和账号风险",
                    NOTICE_SAVE_RISK,
                    ACCENT,
                ))
                .child(legal_notice_section(
                    "03",
                    "使用责任",
                    NOTICE_RESPONSIBILITY,
                    DANGER,
                ));

            if let Some(error) = registry_read_error.as_ref() {
                dialog = dialog.child(
                    div()
                        .p_3()
                        .rounded_md()
                        .bg(rgb(DANGER_DIM))
                        .text_sm()
                        .text_color(rgb(DANGER))
                        .child(format!("{error}。请重新确认。")),
                );
            }

            dialog.footer(
                DialogFooter::new().child(
                    DialogAction::new().child(
                        Button::new("legal-risk-acknowledge")
                            .debug_selector(|| "legal-risk-acknowledge".into())
                            .label("我已了解风险，继续")
                            .primary()
                            .on_click(move |_, window, cx| match acknowledge() {
                                Ok(()) => {
                                    acknowledged_view.update(cx, |view, cx| {
                                        view.legal_acknowledgement_required = false;
                                        if let Some(path) = view.pending_initial_path.take() {
                                            view.open_path(path, cx);
                                        }
                                        cx.notify();
                                    });
                                    window.close_dialog(cx);
                                }
                                Err(error) => {
                                    window.push_notification(
                                        Notification::new().message(format!(
                                            "无法保存确认记录：{error}"
                                        )),
                                        cx,
                                    );
                                }
                            }),
                    ),
                ),
            )
        });
    }

    // ---------------------------------------------------------------- dialogs

    /// Open a save and offer the discovered candidates.
    fn open_open_dialog(
        view: Entity<Self>,
        candidates: Vec<CandidateRow>,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.open_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            let candidates = candidates.clone();
            let mut dialog = dialog
                .title("打开存档")
                .width(px(620.0))
                .child("选择 Steam 存档，或手动选择文件。");

            if candidates.is_empty() {
                dialog = dialog.child("没有找到存档，请手动选择。");
            } else {
                dialog = dialog.children(candidates.iter().enumerate().map(|(index, row)| {
                    let path = row.path.clone();
                    let view = view.clone();
                    let description = row.description.clone();
                    let name = row
                        .path
                        .file_name()
                        .map(|name| name.to_string_lossy().to_string())
                        .unwrap_or_default();
                    div()
                        .id(SharedString::from(format!("cand-{index}")))
                        .debug_selector(move || format!("candidate-{index}"))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .p_3()
                        .rounded_md()
                        .bg(rgb(BG))
                        .child(div().text_sm().text_color(rgb(TEXT)).child(name))
                        .child(div().text_xs().text_color(rgb(MUTED)).child(description))
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(MUTED))
                                .child(format!("{}", path.display())),
                        )
                        .child(
                            Button::new(SharedString::from(format!("open-cand-{index}")))
                                .debug_selector(move || format!("open-cand-{index}"))
                                .label("打开存档")
                                .primary()
                                .on_click(move |_, window, cx| {
                                    // Route through the view: it keeps the task alive and
                                    // applies the snapshot, then closes the dialog.
                                    view.update(cx, |view, cx| view.open_path(path.clone(), cx));
                                    window.close_dialog(cx);
                                }),
                        )
                }));
            }

            dialog.footer(
                DialogFooter::new().child(
                    DialogAction::new().child(Button::new("browse").label("手动选择…").on_click(
                        move |_, window, cx| {
                            let picked = rfd::FileDialog::new()
                                .set_title("选择 HELLDIVERS 2 存档")
                                .add_filter("存档文件", &["sav", "bin"])
                                .pick_file();
                            if let Some(path) = picked {
                                view.update(cx, |view, cx| view.open_path(path, cx));
                                window.close_dialog(cx);
                            }
                        },
                    )),
                ),
            )
        });
    }

    /// Open the save-as dialog.
    fn open_save_as_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(snapshot), Some(diff)) = ({
            let state = self.state.read(cx);
            if state.length_mismatch.is_some() {
                return;
            }
            (state.snapshot.clone(), state.diff.clone())
        }) else {
            self.state.update(cx, |state, cx| {
                state.status = StatusLine::error("请先打开存档".to_string());
                cx.notify();
            });
            return;
        };
        if diff.is_empty() {
            self.state.update(cx, |state, cx| {
                state.status = StatusLine::info("当前没有需要保存的改动".to_string());
                cx.notify();
            });
            return;
        }

        let diff_for_prepare = diff.clone();
        let source = PathBuf::from(&snapshot.path);
        let default_name =
            local_io::default_export_name(None, &local_io::now_stamp().replace([':', '.'], ""));
        let default_dir = source
            .parent()
            .map(|parent| parent.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        let state_entity = self.state.clone();
        let generation = self.state.read(cx).reader.generation().0;

        window.open_dialog(cx, move |dialog, _, _| {
            let state_entity = state_entity.clone();
            let diff = diff_for_prepare.clone();
            let snapshot = snapshot.clone();
            let source = source.clone();
            let default_dir = default_dir.clone();
            let default_name = default_name.clone();
            dialog
                .title("另存副本")
                .width(px(540.0))
                .child("副本按当前预览生成，不包含原存档后来的改动。原存档不变。")
                .when(snapshot.compatibility_warning.is_some(), |dialog| {
                    dialog.child(LENGTH_COMPATIBILITY_NOTICE)
                })
                .child(format!("默认文件名：{default_name}"))
                .child(format!("目录：{}", default_dir.display()))
                .footer(
                    DialogFooter::new().child(
                        DialogAction::new().child(Button::new("ok").label("选择位置并保存")),
                    ),
                )
                .on_ok(move |_, window, cx| {
                    let Some(target) = rfd::FileDialog::new()
                        .set_title("另存副本")
                        .set_directory(&default_dir)
                        .set_file_name(&default_name)
                        .add_filter("HELLDIVERS 2 存档", &["sav"])
                        .save_file()
                    else {
                        return false;
                    };
                    let Some(task) = state_entity.update(cx, |state, cx| {
                        if !state.can_write() || state.reader.generation().0 != generation {
                            return None;
                        }
                        Some(spawn_prepare(
                            source.clone(),
                            snapshot.clone(),
                            diff.clone(),
                            generation,
                            cx,
                        ))
                    }) else {
                        return false;
                    };
                    let state_for_copy = state_entity.clone();
                    window
                        .spawn(cx, async move |window_cx| {
                            let message = match task.await {
                                Ok(prepared) => {
                                    let copy_task = state_for_copy.update(window_cx, |_, cx| {
                                        spawn_copy(prepared, target.clone(), cx)
                                    });
                                    match copy_task.await {
                                        Ok(receipt) => {
                                            let text = format!(
                                                "已另存：{}",
                                                receipt.target_path.display()
                                            );
                                            state_for_copy.update(window_cx, |state, _| {
                                                state.record_copy(receipt);
                                            });
                                            text
                                        }
                                        Err(message) => format!("另存失败：{message}"),
                                    }
                                }
                                Err(message) => format!("无法生成存档：{message}"),
                            };
                            let _ = window_cx.update(|window, cx| {
                                window.push_notification(Notification::new().message(message), cx)
                            });
                        })
                        .detach();
                    true
                })
        });
    }

    /// Open the whole-file restore dialog.
    ///
    /// This replaces *everything*, not just the armor slots, so the dialog lists
    /// the concrete backup files and says so plainly; the head-only
    /// "恢复普通头盔" button on the card stays a separate, smaller action.
    fn open_restore_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        if state.save_in_flight {
            return;
        }
        let Some(target) = state.restore_target.clone() else {
            return;
        };
        let backups = list_backups(state);
        let backup_root = state.workspace.backups_dir();
        let state_entity = self.state.clone();
        let generation = state.reader.generation().0;

        window.open_dialog(cx, move |dialog, _, _| {
            let state_entity = state_entity.clone();
            let target = target.clone();
            let backup_root = backup_root.clone();
            let mut body = dialog
                .title("恢复整份备份")
                .width(px(680.0))
                .child(format!("要恢复的存档：{}", target.display()))
                .child(
                    "恢复会替换整个存档。恢复前会自动备份当前存档。",
                );

            if backups.is_empty() {
                body = body.child("暂无备份。保存存档时会自动创建备份。");
            } else {
                body = body.child("选择要恢复的备份（最新在前）：");
                for entry in backups.iter().take(20) {
                    let path = entry.path.clone();
                    let state_for_row = state_entity.clone();
                    let target_for_row = target.clone();
                    let root_for_row = backup_root.clone();
                    let label = format!(
                        "{} · {}",
                        entry.file_name,
                        format_bytes(entry.size)
                    );
                    body = body.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .py_1()
                            .child(div().text_sm().child(label))
                            .child(
                                Button::new(SharedString::from(format!(
                                    "restore-{}",
                                    entry.file_name
                                )))
                                .debug_selector({
                                    let name = entry.file_name.clone();
                                    move || format!("restore-{name}")
                                })
                                .label("恢复此备份")
                                .on_click(move |_, window, cx| {
                                    let task = state_for_row.update(cx, |state, cx| {
                                        if state.save_in_flight
                                            || state.reader.generation().0 != generation
                                            || state.restore_target.as_ref() != Some(&target_for_row)
                                        {
                                            return None;
                                        }
                                        state.save_in_flight = true;
                                        state.status = StatusLine::info(format!(
                                            "正在恢复 {}",
                                            path.display()
                                        ));
                                        cx.notify();
                                        Some(spawn_restore(
                                            path.clone(),
                                            target_for_row.clone(),
                                            root_for_row.clone(),
                                            cx,
                                        ))
                                    });
                                    let Some(task) = task else {
                                        return;
                                    };
                                    let state_after = state_for_row.clone();
                                    window
                                        .spawn(cx, async move |window_cx| {
                                            let message = match task.await {
                                                Ok(receipt) => {
                                                    let text = receipt.summary();
                                                    state_after.update(window_cx, |state, cx| {
                                                        state.record_restore(generation, receipt);
                                                        cx.notify();
                                                    });
                                                    text
                                                }
                                                Err(message) => {
                                                    state_after.update(window_cx, |state, cx| {
                                                        state.save_in_flight = false;
                                                        if state.reader.generation().0 == generation {
                                                            state.status =
                                                                StatusLine::error(message.clone());
                                                        }
                                                        cx.notify();
                                                    });
                                                    format!("恢复失败：{message}")
                                                }
                                            };
                                            let _ = window_cx;
                                            message
                                        })
                                        .detach();
                                    window.close_dialog(cx);
                                }),
                            ),
                    );
                }
            }

            body.footer(
                DialogFooter::new()
                    .child(DialogAction::new().child(Button::new("cancel").label("关闭"))),
            )
        });
    }

    /// Open the write-back confirmation dialog.
    fn open_commit_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        if state.save_in_flight || !state.can_write() {
            return;
        }
        let (Some(snapshot), Some(diff)) = (state.snapshot.clone(), state.diff.clone()) else {
            return;
        };
        let compatibility = snapshot.compatibility_warning.is_some();
        let source = snapshot.path.clone();
        let summary = if diff.is_empty() && !compatibility {
            "装备与打开时相同，仍可保存到最新存档。".to_string()
        } else {
            diff.summary()
        };
        let details: Vec<_> = [&diff.head, &diff.body]
            .into_iter()
            .filter(|entry| entry.changes)
            .map(|entry| entry.describe())
            .collect();
        let request = CommitRequest {
            snapshot,
            diff,
            generation: state.reader.generation().0,
        };
        let state_entity = self.state.clone();

        window.open_dialog(cx, move |dialog, _, _| {
            let safe_click_state = state_entity.clone();
            let safe_keyboard_state = state_entity.clone();
            let force_state = state_entity.clone();
            let safe_click_request = request.clone();
            let safe_keyboard_request = request.clone();
            let force_request = request.clone();
            let summary = summary.clone();
            let details = details.clone();
            let source = source.clone();
            dialog
                .title("保存存档")
                .width(px(640.0))
                .child(format!("目标：{source}"))
                .child(summary)
                .children(details.into_iter().map(|line| div().child(line)))
                .child("保存前会自动备份，保存后会核对内容。")
                .child(
                    div()
                        .p_3()
                        .rounded_md()
                        .bg(rgb(DANGER_DIM))
                        .text_sm()
                        .text_color(rgb(DANGER))
                        .child(if compatibility {
                            LENGTH_COMPATIBILITY_NOTICE
                        } else {
                            "存档有变化时，“保存”会停止。“保存到最新存档”会覆盖所选部位，保留其他改动。游戏仍可能覆盖本次修改。"
                        }),
                )
                .footer(
                    DialogFooter::new()
                        .when(!compatibility, |footer| {
                            footer.child(
                                Button::new("force-latest")
                                    .debug_selector(|| "action-force-latest".into())
                                    .label("保存到最新存档")
                                    .ghost()
                                    .tooltip("只替换最新存档中所选部位的装备")
                                    .on_click(move |_, window, cx| {
                                        if begin_commit(
                                            force_state.clone(),
                                            force_request.clone(),
                                            CommitMode::ForceLatest,
                                            window,
                                            cx,
                                        ) {
                                            window.close_dialog(cx);
                                        }
                                    }),
                            )
                        })
                        .child(
                            Button::new("safe-write")
                                .debug_selector(|| "action-safe-write".into())
                                .label(if compatibility {
                                    "保留原长度并保存"
                                } else {
                                    "保存"
                                })
                                .primary()
                                .tooltip("存档有变化时取消保存")
                                .on_click(move |_, window, cx| {
                                    if begin_commit(
                                        safe_click_state.clone(),
                                        safe_click_request.clone(),
                                        CommitMode::Safe,
                                        window,
                                        cx,
                                    ) {
                                        window.close_dialog(cx);
                                    }
                                }),
                        ),
                )
                .on_ok(move |_, window, cx| {
                    begin_commit(
                        safe_keyboard_state.clone(),
                        safe_keyboard_request.clone(),
                        CommitMode::Safe,
                        window,
                        cx,
                    )
                })
        });
    }

    fn edit_preset(
        &mut self,
        id: String,
        action: PresetEdit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.managing_preset = None;
        cx.notify();
        let state = self.state.clone();
        let Some(name) = state.read(cx).presets.get(&id).map(|p| p.name.clone()) else {
            return;
        };
        let verb = match action {
            PresetEdit::Pin => {
                state.update(cx, |s, cx| {
                    if let Err(e) = action.apply(s, &id, "") {
                        s.status = StatusLine::error(e);
                    }
                    cx.notify();
                });
                return;
            }
            PresetEdit::Rename => "重命名",
            PresetEdit::Overwrite => "用当前配装覆盖",
            PresetEdit::Delete => "删除",
        };
        let input = cx.new(|cx| InputState::new(window, cx));
        input.update(cx, |i, cx| i.set_value(name.clone(), window, cx));
        window.open_dialog(cx, move |dialog, _, _| {
            let (input, state, id) = (input.clone(), state.clone(), id.clone());
            dialog
                .title(format!("{verb}预设“{name}”"))
                .when(action == PresetEdit::Rename, |d| {
                    d.child(
                        div()
                            .debug_selector(|| "rename-input".into())
                            .child(Input::new(&input).aria_label("新预设名称")),
                    )
                })
                .footer(
                    DialogFooter::new().child(
                        DialogAction::new().child(
                            Button::new("ok")
                                .debug_selector(|| "confirm-preset-edit".into())
                                .label(verb),
                        ),
                    ),
                )
                .on_ok(move |_, window, cx| {
                    let new_name = input.read(cx).value().to_string();
                    let result = state.update(cx, |s, cx| {
                        let result = action.apply(s, &id, &new_name);
                        cx.notify();
                        result
                    });
                    if let Err(e) = result {
                        window.push_notification(Notification::new().message(e), cx);
                        return false;
                    }
                    true
                })
        });
    }

    /// Open the preset dialog.
    fn open_preset_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state_entity = self.state.clone();
        let name_input = self.preset_name_input.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let name_input = name_input.clone();
            let state_entity = state_entity.clone();
            dialog
                .title("保存为预设")
                .width(px(500.0))
                .child("预设只记录头部和身体的装备选择，不包含其他存档内容。")
                .child(Input::new(&name_input).aria_label("预设名称"))
                .footer(
                    DialogFooter::new()
                        .child(DialogAction::new().child(Button::new("ok").label("保存预设"))),
                )
                .on_ok(move |_, window, cx| {
                    let name = name_input.read(cx).value().to_string();
                    if name.trim().is_empty() {
                        window.push_notification(Notification::new().message("请填写预设名称"), cx);
                        return false;
                    }
                    let saved = state_entity.update(cx, |state, cx| {
                        let preset_id = format!("preset_{}", local_io::now_stamp());
                        let Some(preset) = preset_from_draft(state, name.trim(), preset_id) else {
                            state.status = StatusLine::error("当前没有可保存的选择".to_string());
                            cx.notify();
                            return false;
                        };
                        let mut store = state.presets.clone();
                        if let Err(error) = store
                            .upsert(preset.clone())
                            .and_then(|_| state.save_presets(store))
                        {
                            state.status = StatusLine::error(error.to_string());
                            cx.notify();
                            return false;
                        }
                        state.status = StatusLine::info(format!("已保存预设“{}”", preset.name));
                        cx.notify();
                        true
                    });
                    window.push_notification(
                        Notification::new().message(if saved {
                            "预设已保存"
                        } else {
                            "预设未保存"
                        }),
                        cx,
                    );
                    true
                })
        });
    }

    /// Open the catalog import dialog.
    fn open_import_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state_entity = self.state.clone();
        let workspace = self.state.read(cx).workspace.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let state_entity = state_entity.clone();
            let workspace = workspace.clone();
            dialog
                .title("导入装备目录")
                .width(px(560.0))
                .child("选择 JSON 或 CSV 装备目录，预览后再确认导入。")
                .footer(
                    DialogFooter::new()
                        .child(DialogAction::new().child(Button::new("ok").label("选择文件…"))),
                )
                .on_ok(move |_, _, cx| {
                    let Some(path) = rfd::FileDialog::new()
                        .set_title("选择装备目录文件")
                        .add_filter("目录文件", &["json", "csv"])
                        .pick_file()
                    else {
                        return false;
                    };
                    let task = state_entity.update(cx, |_, cx| {
                        spawn_import_catalog(path, workspace.clone(), cx)
                    });
                    let state_for_apply = state_entity.clone();
                    cx.spawn(async move |cx| {
                        let result = task.await;
                        if let BackgroundResult::ImportPreview(result) = result {
                            match *result {
                                Ok(pending) => {
                                    let count = pending.preview.items.len();
                                    let issues = pending.preview.issues.len();
                                    state_for_apply.update(cx, |state, cx| {
                                        state.pending_import = Some(pending);
                                        state.status = StatusLine::info(format!(
                                            "装备目录：{count} 项可用，{issues} 条提示"
                                        ));
                                        cx.notify();
                                    });
                                }
                                Err(message) => {
                                    state_for_apply.update(cx, |state, cx| {
                                        state.status = StatusLine::error(message);
                                        cx.notify();
                                    });
                                }
                            }
                        }
                    })
                    .detach();
                    true
                })
        });
    }

    // ----------------------------------------------------------------- render

    fn render_update_banner(&self, cx: &mut Context<Self>) -> Div {
        let (update_state, can_install) = {
            let state = self.state.read(cx);
            (
                state.update_state.clone(),
                !state.save_in_flight && !state.is_dirty(),
            )
        };
        let base = || {
            div()
                .flex()
                .items_center()
                .gap_3()
                .px_5()
                .py_2()
                .bg(rgb(CARD_BG))
                .border_b_1()
                .border_color(rgb(CARD_BORDER))
        };
        let releases_button = |cx: &mut Context<Self>| {
            Button::new("open-releases-page")
                .debug_selector(|| "update-open-releases".into())
                .label("打开下载页面")
                .on_click(cx.listener(|view, _, _, cx| view.open_releases_page(cx)))
        };
        let dismiss_button = |cx: &mut Context<Self>| {
            Button::new("dismiss-update")
                .label("关闭")
                .ghost()
                .on_click(cx.listener(|view, _, _, cx| {
                    view.state.update(cx, |state, cx| {
                        state.update_state = UpdateState::Idle;
                        cx.notify();
                    });
                }))
        };

        match update_state {
            UpdateState::Idle => div(),
            UpdateState::Checking => base()
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(ACCENT))
                        .child("正在检查更新…"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(MUTED))
                        .child(format!("当前版本：{CURRENT_RELEASE_TAG}")),
                ),
            UpdateState::UpToDate(release) => base()
                .child(div().text_sm().text_color(rgb(OK)).child("已是最新版本"))
                .child(
                    div()
                        .flex_1()
                        .text_xs()
                        .text_color(rgb(MUTED))
                        .child(release.tag),
                )
                .child(dismiss_button(cx)),
            UpdateState::Available(release) => {
                let release_for_download = release.clone();
                base()
                    .child(div().text_sm().text_color(rgb(ACCENT)).child("发现新版本"))
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(rgb(TEXT))
                            .child(format!(
                                "{} · {}",
                                release.tag,
                                format_bytes(release.package.size)
                            )),
                    )
                    .child(
                        Button::new("download-update")
                            .debug_selector(|| "update-download".into())
                            .label("下载更新")
                            .primary()
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.start_update_download(release_for_download.clone(), cx);
                            })),
                    )
                    .child(releases_button(cx))
                    .child(dismiss_button(cx))
            }
            UpdateState::Downloading(release, received) => {
                let total = release.package.size;
                let downloaded = received.min(total);
                let percent = downloaded.saturating_mul(100) / total.max(1);
                base()
                    .flex_col()
                    .items_stretch()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(ACCENT))
                                    .child("正在下载并校验…"),
                            )
                            .child(div().flex_1())
                            .child(
                                div()
                                    .debug_selector(|| "update-download-percent".into())
                                    .text_sm()
                                    .text_color(rgb(ACCENT))
                                    .child(format!("{percent}%")),
                            ),
                    )
                    .child(div().text_xs().text_color(rgb(MUTED)).child(format!(
                        "{} / {} · {}",
                        format_bytes(downloaded),
                        format_bytes(total),
                        release.package.name
                    )))
                    .child(
                        div()
                            .debug_selector(|| "update-download-progress".into())
                            .flex()
                            .w_full()
                            .h(px(6.0))
                            .rounded_full()
                            .bg(rgb(CARD_BORDER))
                            .child(
                                div()
                                    .debug_selector(|| "update-download-progress-fill".into())
                                    .w(relative(percent as f32 / 100.0))
                                    .h_full()
                                    .rounded_full()
                                    .bg(rgb(ACCENT)),
                            ),
                    )
            }
            UpdateState::Downloaded(release, receipt) => {
                let release_for_install = release.clone();
                let receipt_for_install = receipt.clone();
                base()
                    .child(div().text_sm().text_color(rgb(OK)).child(if can_install {
                        "下载完成，文件校验通过"
                    } else {
                        "请先保存或撤销改动，再安装更新"
                    }))
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child(format!("{} · {}", release.tag, receipt.path.display())),
                    )
                    .child(
                        Button::new("install-update")
                            .debug_selector(|| "update-install".into())
                            .label("安装并重启")
                            .primary()
                            .when(!can_install, |button| button.disabled(true))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.start_update_install(
                                    release_for_install.clone(),
                                    receipt_for_install.clone(),
                                    cx,
                                );
                            })),
                    )
            }
            UpdateState::Installing(release) => base()
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(ACCENT))
                        .child("正在安装更新并准备重启…"),
                )
                .child(
                    div()
                        .flex_1()
                        .text_xs()
                        .text_color(rgb(MUTED))
                        .child(release.tag),
                ),
            UpdateState::CheckFailed(message) => base()
                .border_color(rgb(DANGER))
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(DANGER))
                        .child("检查更新失败"),
                )
                .child(
                    div()
                        .flex_1()
                        .text_xs()
                        .text_color(rgb(TEXT))
                        .child(message),
                )
                .child(releases_button(cx))
                .child(dismiss_button(cx)),
            UpdateState::DownloadFailed(message) => base()
                .border_color(rgb(DANGER))
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(DANGER))
                        .child("下载更新失败"),
                )
                .child(
                    div()
                        .flex_1()
                        .text_xs()
                        .text_color(rgb(TEXT))
                        .child(message),
                )
                .child(releases_button(cx))
                .child(dismiss_button(cx)),
            UpdateState::InstallFailed(message) => base()
                .border_color(rgb(DANGER))
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(DANGER))
                        .child("安装更新失败"),
                )
                .child(
                    div()
                        .flex_1()
                        .text_xs()
                        .text_color(rgb(TEXT))
                        .child(message),
                )
                .child(releases_button(cx))
                .child(dismiss_button(cx)),
        }
    }

    fn render_header(&self, cx: &mut Context<Self>) -> Div {
        const QQ_GROUP: &str = "364057904";
        let copied = self.qq_feedback.is_some();
        let state = self.state.read(cx);
        let file_name = state.snapshot.as_ref().map(|snapshot| {
            PathBuf::from(&snapshot.path)
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| "已打开存档".into())
        });
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .gap_4()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(rgb(CARD_BORDER))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(div().text_lg().font_semibold().child("双甲配置器"))
                    .child(div().text_sm().text_color(rgb(MUTED)).child("HELLDIVERS 2"))
                    .child(
                        div()
                            .id("qq-group")
                            .debug_selector(|| "copy-qq-group".into())
                            .flex_shrink_0()
                            .cursor_pointer()
                            .flex()
                            .size(px(26.))
                            .items_center()
                            .justify_center()
                            .rounded_md()
                            .hover(|style| style.bg(rgb(CARD_BORDER)))
                            .child(
                                gpui_kit::svg()
                                    .data(include_bytes!("penguin.svg"))
                                    .text_color(rgb(MUTED))
                                    .size(px(19.)),
                            )
                            .tooltip(|window, cx| {
                                Tooltip::element(|_, _| {
                                    div()
                                        .debug_selector(|| "qq-invite".into())
                                        .child(format!("加入 QQ 群 {QQ_GROUP} · 点击复制群号"))
                                })
                                .build(window, cx)
                            })
                            .on_click(cx.listener(|view, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(QQ_GROUP.into()));
                                if cx
                                    .read_from_clipboard()
                                    .and_then(|item| item.text())
                                    .as_deref()
                                    != Some(QQ_GROUP)
                                {
                                    return;
                                }
                                view.qq_feedback = Some(cx.spawn(async move |view, cx| {
                                    cx.background_executor().timer(Duration::from_secs(3)).await;
                                    let _ = view.update(cx, |view, cx| {
                                        view.qq_feedback = None;
                                        cx.notify();
                                    });
                                }));
                                cx.notify();
                            })),
                    )
                    .when(copied, |row| {
                        row.child(
                            div()
                                .debug_selector(|| "qq-copied".into())
                                .text_sm()
                                .text_color(rgb(OK))
                                .child("已复制群号"),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .text_sm()
                            .truncate()
                            .text_color(rgb(MUTED))
                            .child(file_name.unwrap_or_else(|| "请先打开存档".into())),
                    )
                    .when(state.watching, |this| {
                        this.child(div().text_xs().text_color(rgb(OK)).child("监视中"))
                    })
                    .when(state.snapshot.is_some() && !state.can_write(), |this| {
                        this.child(div().text_xs().text_color(rgb(DANGER)).child("只读"))
                    })
                    .when(
                        state.can_write()
                            && state
                                .snapshot
                                .as_ref()
                                .is_some_and(|snapshot| snapshot.compatibility_warning.is_some()),
                        |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(ACCENT))
                                    .child("存档长度异常"),
                            )
                        },
                    ),
            )
    }

    fn render_slot_card(&self, slot: TargetSlot, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        let is_head = slot == TargetSlot::Head;
        let (label, sub_label, item_key) = if is_head {
            (
                state.head_label(),
                if state.head_is_armor_in_helmet_slot() {
                    "身体护甲用作头部装备"
                } else {
                    "可选身体护甲或头盔"
                },
                state.head_item_key(),
            )
        } else {
            (
                state.body_label(),
                if state.body_locked() {
                    "已锁定，保留原装备"
                } else {
                    "可更换身体护甲"
                },
                state.body_item_key(),
            )
        };
        let selected_here = state.target_slot == slot;
        let locked = !is_head && state.body_locked();
        let has_selection = item_key.is_some();
        let body_id = state.current_body_id();

        div()
            .id(if is_head { "head-card" } else { "body-card" })
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded_sm()
            .bg(rgb(CARD_BG))
            .border_1()
            .border_color(rgb(if selected_here { ACCENT } else { CARD_BORDER }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .text_color(rgb(if selected_here { ACCENT } else { TEXT }))
                            .child(if is_head { "头部" } else { "身体" }),
                    )
                    .child(div().text_xs().text_color(rgb(MUTED)).child(sub_label)),
            )
            .child(
                div()
                    .min_w_0()
                    .text_base()
                    .font_semibold()
                    .text_color(rgb(TEXT))
                    .truncate()
                    .child(label),
            )
            .when_some(
                state
                    .slot_item(slot)
                    .filter(|item| item.item_type == ItemType::Armor),
                |card, item| {
                    let mut parts: Vec<String> = item
                        .metadata
                        .display_tags()
                        .into_iter()
                        .map(|t| loadout_domain::catalog::passive_name(t).to_owned())
                        .collect();
                    parts.extend(
                        item.metadata
                            .passive_description
                            .clone()
                            .filter(|s| !s.trim().is_empty()),
                    );
                    let key = item.item_key.clone();
                    let side = if is_head { "head" } else { "body" };
                    card.when(!parts.is_empty(), |card| {
                        card.child(
                            div()
                                .debug_selector(move || format!("{side}-passive-{key}"))
                                .text_xs()
                                .text_color(rgb(MUTED))
                                .child(parts.join(" · ")),
                        )
                    })
                },
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        Button::new(if is_head { "pick-head" } else { "pick-body" })
                            .debug_selector(move || {
                                if is_head {
                                    "card-head".into()
                                } else {
                                    "card-body".into()
                                }
                            })
                            .label(if selected_here {
                                "正在选择"
                            } else if is_head {
                                "选择头部装备"
                            } else {
                                "选择身体装备"
                            })
                            .when(selected_here, |button| button.primary())
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.state.update(cx, |state, cx| {
                                    state.target_slot = slot;
                                    state.status = StatusLine::info(match slot {
                                        TargetSlot::Head => "正在选择头部装备".to_string(),
                                        TargetSlot::Body => "正在选择身体装备".to_string(),
                                    });
                                    cx.notify();
                                });
                                let query = {
                                    let state = view.state.read(cx);
                                    match slot {
                                        TargetSlot::Head => state.head_query.clone(),
                                        TargetSlot::Body => state.body_query.clone(),
                                    }
                                };
                                view.search_input.update(cx, |input, cx| {
                                    input.set_value(query, window, cx);
                                });
                            })),
                    )
                    .when(has_selection, |this| {
                        this.child(
                            Button::new(if is_head { "clear-head" } else { "clear-body" })
                                .label(if is_head {
                                    "恢复头部装备"
                                } else {
                                    "恢复身体装备"
                                })
                                .ghost()
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.state.update(cx, |state, cx| {
                                        let Some(draft) = state.draft.as_mut() else {
                                            return;
                                        };
                                        if is_head {
                                            draft.revert_head();
                                            state.status = StatusLine::info(
                                                "已恢复存档中的头部装备".to_string(),
                                            );
                                        } else {
                                            draft.revert_body();
                                            state.status = StatusLine::info(
                                                "已恢复存档中的身体装备".to_string(),
                                            );
                                        }
                                        state.refresh_diff();
                                        cx.notify();
                                    });
                                })),
                        )
                    })
                    .when(!is_head && body_id.is_some(), |this| {
                        this.child(
                            Button::new("copy-body-id-to-head")
                                .debug_selector(|| "action-copy-body-id-to-head".into())
                                .label("用作头部装备")
                                .tooltip("将这件身体护甲用于头部，包括未收录的装备")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.copy_body_id_to_head(cx);
                                })),
                        )
                    })
                    .when(!is_head, |this| {
                        this.child(
                            Button::new("toggle-body-lock")
                                .debug_selector(|| "toggle-body-lock".into())
                                .label(if locked {
                                    "解锁身体"
                                } else {
                                    "锁定身体"
                                })
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.state.update(cx, |state, cx| {
                                        if let Some(draft) = state.draft.as_mut() {
                                            let next = !draft.body_locked();
                                            draft.set_body_locked(next);
                                            state.status = StatusLine::info(if next {
                                                "已锁定身体，保留原装备".to_string()
                                            } else {
                                                "已解锁身体，可更换护甲".to_string()
                                            });
                                        }
                                        state.refresh_diff();
                                        cx.notify();
                                    });
                                })),
                        )
                    }),
            )
    }

    fn render_browser(&mut self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let items = state.browser_items();
        let count = items.len();
        let entries = BrowserRow::rows(items, self.grouped, &self.expanded);
        let entries_changed = entries != self.browser_entries;
        if entries_changed {
            self.browser_list
                .reset_with_uniform_height(entries.len(), px(92.0));
            self.browser_entries = entries;
        }
        let filter = state.type_filter;
        let weight_filter = state.weight_filter;
        let favorites_only = state.favorites_only;
        let recent_only = state.recent_only;
        let empty_catalog = state.catalog.is_empty();
        let locked = state.target_slot == TargetSlot::Body && state.body_locked();
        // GPUI 0.3.5 clears off-screen height hints when it measures a new width.
        // Restore them on the following frame, without measuring the whole catalog.
        let measured_width = self.browser_list.viewport_bounds().size.width;
        let width_changed = measured_width != self.browser_width;
        if width_changed {
            self.browser_width = measured_width;
            self.browser_list.clone().with_uniform_item_height(px(92.0));
        }
        if entries_changed || width_changed {
            cx.notify();
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap_2()
            .border_t_1()
            .border_color(rgb(CARD_BORDER))
            .pt_3()
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_3()
                    .child(div().text_base().font_semibold().child("装备库"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child(format!("{count} 件")),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("group-passives")
                            .debug_selector(|| "group-passives".into())
                            .label("按被动分组")
                            .toggled(self.grouped)
                            .when(self.grouped, |button| button.primary())
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.grouped = !view.grouped;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("recent-only")
                            .debug_selector(|| "recent-only".into())
                            .label("最近使用")
                            .toggled(recent_only)
                            .when(recent_only, |button| button.primary())
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.state.update(cx, |state, cx| {
                                    state.recent_only = !state.recent_only;
                                    cx.notify();
                                });
                            })),
                    )
                    .child(
                        Button::new("favorites-only")
                            .debug_selector(|| "favorites-only".into())
                            .label("仅收藏")
                            .toggled(favorites_only)
                            .when(favorites_only, |button| button.primary())
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.state.update(cx, |state, cx| {
                                    state.favorites_only = !state.favorites_only;
                                    cx.notify();
                                });
                            })),
                    )
                    .children(
                        [
                            ("全部", None),
                            ("身体护甲", Some(ItemType::Armor)),
                            ("头盔", Some(ItemType::Helmet)),
                        ]
                        .into_iter()
                        .map(|(label, value)| {
                            Button::new(SharedString::from(format!("filter-{label}")))
                                .label(label)
                                .when(filter == value, |button| button.primary())
                                .when(filter != value, |button| button.ghost())
                                .toggled(filter == value)
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.state.update(cx, |state, cx| {
                                        state.type_filter = value;
                                        cx.notify();
                                    });
                                }))
                        }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(
                        Input::new(&self.search_input).aria_label("搜索装备名称、被动或 ID"),
                    ))
                    .children(
                        [
                            ("weight-all", None),
                            ("weight-light", Some(loadout_domain::WeightClass::Light)),
                            ("weight-medium", Some(loadout_domain::WeightClass::Medium)),
                            ("weight-heavy", Some(loadout_domain::WeightClass::Heavy)),
                        ]
                        .into_iter()
                        .map(|(key, weight)| {
                            Button::new(key)
                                .debug_selector(move || key.into())
                                .label(weight.map(|w| w.label()).unwrap_or("不限重量"))
                                .toggled(weight_filter == weight)
                                .when(weight_filter == weight, |b| b.primary())
                                .when(weight_filter != weight, |b| b.ghost())
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.state.update(cx, |s, cx| {
                                        s.weight_filter = weight;
                                        cx.notify();
                                    })
                                }))
                        }),
                    ),
            )
            .when(locked, |this| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(rgb(ACCENT))
                        .child("请先解锁身体，再选择装备。"),
                )
            })
            .child(
                div()
                    .id("browser-list")
                    .debug_selector(|| "armor-browser-list".into())
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .when(count == 0, |this| {
                        this.child(
                            div()
                                .flex()
                                .flex_col()
                                .size_full()
                                .items_center()
                                .justify_center()
                                .gap_2()
                                .text_sm()
                                .text_color(rgb(MUTED))
                                .child(if empty_catalog {
                                    "装备库为空，请先导入装备目录。"
                                } else if recent_only {
                                    "最近使用的装备中没有匹配项。"
                                } else if favorites_only {
                                    "没有符合条件的收藏。关闭“仅收藏”可查看其他装备。"
                                } else {
                                    "没有找到装备，试试其他名称或 ID。"
                                }),
                        )
                    })
                    .when(count > 0, |this| {
                        this.child(
                            list(
                                self.browser_list.clone(),
                                cx.processor(|view, index, _, cx| {
                                    view.render_browser_row(index, cx)
                                }),
                            )
                            .size_full(),
                        )
                        .vertical_scrollbar(&self.browser_list)
                    }),
            )
    }

    fn compare_armor(&self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        let Some(candidate) = state.catalog.get(key).cloned() else {
            return;
        };
        let current = state.slot_item(state.target_slot).cloned();
        let current_name = match state.target_slot {
            TargetSlot::Head => state.head_label(),
            TargetSlot::Body => state.body_label(),
        };
        let delta = current
            .as_ref()
            .and_then(|item| armor_stats(&item.item_key))
            .zip(armor_stats(key))
            .map(|(a, b)| [b[0] - a[0], b[1] - a[1], b[2] - a[2]]);
        window.open_dialog(cx, move |dialog, _, _| {
            let column =
                |label: &'static str, name: String, item: Option<&loadout_domain::Item>| {
                    let stats = item
                        .and_then(|i| armor_stats(&i.item_key))
                        .map(|[r, s, t]| format!("护甲评级 {r} · 速度 {s} · 耐力恢复 {t}"))
                        .unwrap_or_else(|| "基础属性未知".into());
                    let passive = item
                        .map(|i| passive_labels(i.metadata.display_tags()))
                        .unwrap_or_default();
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_3()
                        .bg(rgb(CARD_BG))
                        .child(div().text_xs().text_color(rgb(MUTED)).child(label))
                        .child(name)
                        .child(div().text_sm().child(stats))
                        .child(div().text_sm().text_color(rgb(ACCENT)).child(passive))
                        .child(
                            div().text_sm().child(
                                item.and_then(|i| i.metadata.passive_description.clone())
                                    .unwrap_or_else(|| "暂无被动说明".into()),
                            ),
                        )
                };
            dialog
                .title("装备对比")
                .width(px(720.))
                .child("属性资料截至 2026-12-22，可能与当前版本不同。")
                .child(
                    div()
                        .flex()
                        .gap_3()
                        .child(column("当前装备", current_name.clone(), current.as_ref()))
                        .child(column("候选装备", candidate.label(), Some(&candidate))),
                )
                .when_some(delta, |d, [r, s, t]| {
                    d.child(
                        div()
                            .debug_selector(move || format!("delta-{r}-{s}-{t}"))
                            .child(format!(
                                "候选 − 当前：护甲评级 {r:+} · 速度 {s:+} · 耐力恢复 {t:+}"
                            )),
                    )
                })
                .footer(
                    DialogFooter::new().child(
                        DialogAction::new().child(
                            Button::new("ok")
                                .label("关闭对比")
                                .debug_selector(|| "close-comparison".into()),
                        ),
                    ),
                )
                .on_ok(|_, _, _| true)
        });
    }

    fn render_browser_row(&self, index: usize, cx: &Context<Self>) -> gpui_kit::AnyElement {
        let state = self.state.read(cx);
        let (item_type, id, show_description) = match self.browser_entries.get(index) {
            None => return div().into_any_element(),
            Some(BrowserRow::Item {
                kind,
                id,
                show_description,
            }) => (*kind, *id, *show_description),
            Some(BrowserRow::Group {
                tags,
                count,
                description,
            }) => {
                let tags = tags.clone();
                let open = self.expanded.contains(&tags);
                let name = if tags.is_empty() {
                    "无被动标签".to_string()
                } else {
                    passive_labels(tags.iter().map(String::as_str))
                };
                let arrow = if open { "▾" } else { "▸" };
                return div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .border_b_1()
                    .border_color(rgb(CARD_BORDER))
                    .child(
                        Button::new(SharedString::from(format!("passive-group-{index}")))
                            .debug_selector(move || format!("passive-group-{index}"))
                            .label(format!("{arrow} {name} · {count} 件"))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                if !view.expanded.remove(&tags) {
                                    view.expanded.insert(tags.clone());
                                }
                                cx.notify();
                            })),
                    )
                    .when_some(description.clone(), |row, text| {
                        row.child(div().text_xs().text_color(rgb(MUTED)).child(text))
                    })
                    .into_any_element();
            }
        };
        let Some(item) = state.catalog.get_typed(id, item_type) else {
            return div().into_any_element();
        };
        let selected = state.draft.as_ref().is_some_and(|draft| {
            let intent = match state.target_slot {
                TargetSlot::Head => &draft.intent().head,
                TargetSlot::Body => &draft.intent().body,
            };
            matches!(intent, SlotIntent::Set { item: selected } if selected.item_key == item.item_key)
        });
        let locked = state.target_slot == TargetSlot::Body && state.body_locked();
        let usable = player_usable(item) && slot_accepts(state.target_slot, item.item_type);
        let disabled = locked || !usable || !state.can_write() || state.save_in_flight;
        let key = item.item_key.clone();
        let key_for_click = key.clone();
        let favorite_key = key.clone();
        let compare_key = key.clone();
        let details = format!(
            "{} · 0x{:08X} · {}",
            display_name(item),
            item.id_u32,
            item.item_type.label()
        );
        div()
            .id(SharedString::from(format!("item-{key}")))
            .debug_selector(move || format!("browser-row-{index}"))
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .px_3()
            .py_3()
            .min_h(px(76.0))
            .border_b_1()
            .border_color(rgb(CARD_BORDER))
            .bg(rgb(if selected { ACCENT_DIM } else { BG }))
            .children(self.artwork.thumbnail(&key, &display_name(item)))
            .child(
                div()
                    .id(SharedString::from(format!("item-details-{key}")))
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .flex_col()
                    .gap_1()
                    .tooltip(move |window, cx| Tooltip::new(details.clone()).build(window, cx))
                    .child(div().text_sm().font_semibold().child(display_name(item)))
                    .when(item.item_type == ItemType::Armor, |row| {
                        let weight = item.metadata.weight_class.map(|w| w.label()).unwrap_or("重量未知");
                        let (text, selector) = match armor_stats(&key) {
                            Some([rating, speed, stamina]) => (format!("{weight} · 护甲评级 {rating} · 速度 {speed} · 耐力恢复 {stamina}"),format!("stats-{rating}-{speed}-{stamina}")),
                            None => (format!("{weight} · 基础属性未知"), "stats-unknown".to_string()),
                        };
                        row.child(div().id(SharedString::from(format!("panel-{key}")))
                            .text_xs().text_color(rgb(MUTED)).debug_selector(move || selector.clone())
                            .tooltip(|window,cx| Tooltip::new("基础属性（2026-12-22），未额外计入被动效果。\nDionatha Goulart · https://github.com/DionathaGoulart/Helldivers-api\nThe Helldivers Wiki · https://helldivers.wiki.gg\n按装备键整理 · https://creativecommons.org/licenses/by-nc-sa/4.0/").build(window,cx))
                            .child(text))
                    })
                    .when(
                        !self.grouped && !item.metadata.display_tags().is_empty(),
                        |this| {
                            let key = key.clone();
                            this.child(
                                div()
                                    .debug_selector(move || format!("passive-name-{key}"))
                                    .text_xs()
                                    .text_color(rgb(MUTED))
                                    .child(
                                        item.metadata.display_tags().into_iter()
                                            .map(|t| {
                                                let zh = loadout_domain::catalog::passive_name(t);
                                                if zh == t {
                                                    t.to_owned()
                                                } else {
                                                    format!("{zh} · {t}")
                                                }
                                            })
                                            .collect::<Vec<_>>()
                                            .join("、"),
                                    ),
                            )
                        },
                    )
                    .when_some(
                        item.metadata
                            .passive_description
                            .as_ref()
                            .filter(|_| show_description),
                        |this, description| {
                            let key = key.clone();
                            this.child(
                                div()
                                    .debug_selector(move || format!("passive-description-{key}"))
                                    .text_xs()
                                    .text_color(rgb(MUTED))
                                    .child(description.clone()),
                            )
                        },
                    ),
            )
            .child(
                Button::new(SharedString::from(format!("compare-{key}")))
                    .debug_selector(move || format!("compare-row-{index}"))
                    .label("对比").ghost().disabled(state.snapshot.is_none())
                    .on_click(cx.listener(move |view,_,window,cx| view.compare_armor(&compare_key,window,cx))),
            )
            .child(
                Button::new(SharedString::from(format!("favorite-{key}")))
                    .debug_selector(move || format!("favorite-row-{index}"))
                    .ghost()
                    .label(if item.favorite { "★" } else { "☆" })
                    .tooltip(if item.favorite {
                        "取消收藏"
                    } else {
                        "收藏"
                    })
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.state.update(cx, |state, cx| {
                            state.toggle_favorite(&favorite_key);
                            cx.notify();
                        });
                    })),
            )
            .child(
                Button::new(SharedString::from(format!("pick-{key}")))
                    .debug_selector(move || format!("pick-{key}"))
                    .label(if selected {
                        "已选择"
                    } else if !usable {
                        "不可用"
                    } else {
                        "选择"
                    })
                    .when(selected, |button| button.primary())
                    .disabled(disabled)
                    .tooltip(if !state.can_write() {
                        "请先打开可编辑的存档"
                    } else if locked {
                        "请先解锁身体"
                    } else if !usable {
                        "此装备不能用于当前部位"
                    } else {
                        "用于当前选择的部位"
                    })
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.select_item(&key_for_click, cx);
                    })),
            )
            .into_any_element()
    }

    fn render_diff_bar(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let summary = state
            .diff
            .as_ref()
            .map(|diff| diff.summary())
            .unwrap_or_else(|| "打开存档，选择装备后保存".to_string());
        let dirty = state.is_dirty();
        let can_write = state.can_write();
        let busy = state.save_in_flight;
        let in_conflict = state.in_conflict();
        let can_undo = state.can_undo();
        let state_label = if busy {
            "正在保存"
        } else if state.length_mismatch.is_some() {
            "仅可诊断"
        } else if in_conflict {
            "存档已被其他程序修改"
        } else if dirty {
            "有未保存的改动"
        } else {
            "无改动"
        };
        let state_color = if state.length_mismatch.is_some() {
            DANGER
        } else if state.snapshot.is_none() {
            MUTED
        } else if in_conflict {
            DANGER
        } else if dirty || busy {
            ACCENT
        } else {
            OK
        };

        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap_2()
            .px_5()
            .py_3()
            .bg(rgb(CARD_BG))
            .border_t_1()
            .border_color(rgb(if in_conflict {
                DANGER
            } else if dirty {
                ACCENT
            } else {
                CARD_BORDER
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(rgb(state_color))
                                    .child(state_label),
                            )
                            .child(div().text_sm().text_color(rgb(MUTED)).child(summary)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("undo")
                                    .debug_selector(|| "action-undo".into())
                                    .label("撤销")
                                    .tooltip("撤销上一步配装操作")
                                    .when(!can_undo, |button| button.disabled(true))
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.state.update(cx, |state, cx| {
                                            if let Some(draft) = state.draft.as_mut() {
                                                draft.undo();
                                                state.refresh_diff();
                                            }
                                            cx.notify();
                                        });
                                    })),
                            )
                            .child(
                                Button::new("save-as")
                                    .debug_selector(|| "action-save-as".into())
                                    .label("另存副本")
                                    .tooltip("保留原存档，将配装写入新文件")
                                    .when(!dirty || !can_write || busy, |button| {
                                        button.disabled(true)
                                    })
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        view.open_save_as_dialog(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("commit")
                                    .debug_selector(|| "action-commit".into())
                                    .label(if busy {
                                        "正在保存…"
                                    } else {
                                        "保存存档"
                                    })
                                    .tooltip("保存前自动备份原存档")
                                    .primary()
                                    .loading(busy)
                                    .when(!dirty || !can_write || busy, |button| {
                                        button.disabled(true)
                                    })
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        view.open_commit_dialog(window, cx);
                                    })),
                            ),
                    ),
            )
            .when(in_conflict, |this| {
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .bg(rgb(DANGER_DIM))
                        .text_sm()
                        .text_color(rgb(DANGER))
                        .child("!")
                        .child(
                            "可另存副本，或点击“保存存档”后选择“保存到最新存档”。",
                        ),
                )
            })
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let watching = state.watching;
        let has_snapshot = state.snapshot.is_some();
        let has_length_mismatch = state.length_mismatch.is_some();
        let can_restore = state.restore_target.is_some();
        let busy = state.save_in_flight;
        let diagnostics = state.show_diagnostics;
        let update_busy = state.update_state.is_busy();
        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap_2()
            .px_4()
            .py_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("open-save")
                            .debug_selector(|| "toolbar-open".into())
                            .label("打开存档")
                            .when(!has_snapshot, |button| button.primary())
                            .disabled(busy)
                            .on_click(cx.listener(|view, _, _, cx| {
                                let start = view
                                    .state
                                    .read(cx)
                                    .snapshot
                                    .as_ref()
                                    .map(|snapshot| PathBuf::from(&snapshot.path))
                                    .and_then(|path| {
                                        path.parent().map(|parent| parent.to_path_buf())
                                    });
                                let mut dialog = rfd::FileDialog::new()
                                    .set_title("选择 HELLDIVERS 2 存档")
                                    .add_filter("存档文件", &["sav", "bin"]);
                                if let Some(start) = start {
                                    dialog = dialog.set_directory(start);
                                }
                                if let Some(path) = dialog.pick_file() {
                                    view.open_path(path, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("discover")
                            .debug_selector(|| "toolbar-discover".into())
                            .label("自动查找")
                            .ghost()
                            .disabled(busy)
                            .tooltip("查找 Steam 存档")
                            .on_click(cx.listener(|view, _, window, cx| {
                                let task = view.state.update(cx, |_, cx| spawn_discover(cx));
                                let view = cx.entity();
                                window
                                    .spawn(cx, async move |window_cx| {
                                        let result = task.await;
                                        let _ = window_cx.update(|window, cx| {
                                            view.update(cx, |view, cx| {
                                                view.apply_background(result, cx)
                                            });
                                            let candidates =
                                                view.read(cx).state.read(cx).candidates.clone();
                                            WorkspaceView::open_open_dialog(
                                                view.clone(),
                                                candidates,
                                                window,
                                                cx,
                                            );
                                        });
                                    })
                                    .detach();
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("trial-notes")
                            .debug_selector(|| "trial-notes".into())
                            .label("实测记录")
                            .ghost()
                            .on_click(cx.listener(|view, _, window, cx| {
                                let state = view.state.clone();
                                state.update(cx, |s, cx| super::trials::open(s, window, cx));
                            })),
                    )
                    .child(
                        Button::new("presets-toggle")
                            .debug_selector(|| "toolbar-presets".into())
                            .label("预设")
                            .ghost()
                            .toggled(self.show_presets)
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.show_presets = !view.show_presets;
                                if view.show_presets {
                                    view.state.update(cx, |state, cx| {
                                        if state.show_diagnostics {
                                            state.show_diagnostics = false;
                                            cx.notify();
                                        }
                                    });
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("tools-toggle")
                            .debug_selector(|| "toolbar-tools".into())
                            .label(if self.show_tools {
                                "收起工具"
                            } else {
                                "更多工具"
                            })
                            .ghost()
                            .toggled(self.show_tools)
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.show_tools = !view.show_tools;
                                cx.notify();
                            })),
                    ),
            )
            .when(self.show_tools, |this| {
                this.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(
                            Button::new("import")
                                .debug_selector(|| "toolbar-import".into())
                                .label("导入装备目录")
                                .ghost()
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.open_import_dialog(window, cx);
                                })),
                        )
                        .child(
                            Button::new("restore")
                                .debug_selector(|| "toolbar-restore".into())
                                .label("恢复整份备份")
                                .ghost()
                                .disabled(!can_restore || busy)
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.open_restore_dialog(window, cx);
                                })),
                        )
                        .child(
                            Button::new("watch")
                                .debug_selector(|| "toolbar-watch".into())
                                .label(if watching {
                                    "停止监视"
                                } else {
                                    "开始监视"
                                })
                                .ghost()
                                .toggled(watching)
                                .disabled(!has_snapshot || (has_length_mismatch && !watching))
                                .tooltip("存档变化时自动读取最新内容")
                                .on_click(cx.listener(|view, _, _, cx| {
                                    let start = {
                                        let state = view.state.read(cx);
                                        !state.watching
                                            && state.snapshot.is_some()
                                            && state.length_mismatch.is_none()
                                    };
                                    if start {
                                        view.start_watching(cx);
                                    } else {
                                        view.state.update(cx, |state, cx| {
                                            state.watching = false;
                                            state.watch_task = None;
                                            state.status = StatusLine::info("已停止监视");
                                            cx.notify();
                                        });
                                    }
                                })),
                        )
                        .child(
                            Button::new("check-update")
                                .debug_selector(|| "toolbar-update".into())
                                .label(if update_busy {
                                    "更新处理中…"
                                } else {
                                    "检查更新"
                                })
                                .ghost()
                                .disabled(update_busy)
                                .tooltip(format!("当前版本：{CURRENT_RELEASE_TAG}"))
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.start_update_check(cx);
                                })),
                        )
                        .child(
                            Button::new("diagnostics")
                                .debug_selector(|| "toolbar-diagnostics".into())
                                .label(if diagnostics {
                                    "收起文件信息"
                                } else {
                                    "文件信息"
                                })
                                .ghost()
                                .toggled(diagnostics)
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.show_presets = false;
                                    view.state.update(cx, |state, cx| {
                                        state.show_diagnostics = !state.show_diagnostics;
                                        cx.notify();
                                    });
                                })),
                        ),
                )
            })
    }

    fn render_diagnostics(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let mut lines: Vec<String> = Vec::new();
        if let Some(diagnostic) = state.length_diagnostic_lines() {
            lines.extend(diagnostic);
            if state.length_mismatch.is_some() && state.snapshot.is_some() {
                lines.push("以下存档信息来自上次读取成功的版本。".into());
            } else if state.length_mismatch.is_none() {
                lines.push(LENGTH_COMPATIBILITY_NOTICE.into());
            }
        }
        if let Some(diff) = state.diff.as_ref() {
            lines.extend(diff.technical_lines());
        }
        if let Some(snapshot) = state.snapshot.as_ref() {
            lines.push(format!("路径  {}", snapshot.path));
            lines.push(format!("SHA256  {}", snapshot.sha256));
            lines.push(format!("外层 CRC32  0x{:08X}", snapshot.outer_crc32));
            lines.push(format!("内层 Murmur64A  0x{:08X}", snapshot.inner_low32));
            lines.push(format!("正文长度  {} 字节", snapshot.payload.len()));
            lines.push(format!(
                "槽位  头部 {}  /  身体 {}",
                snapshot
                    .head_id()
                    .map(|id| format!("0x{id:08X}"))
                    .unwrap_or_else(|| "—".into()),
                snapshot
                    .body_id()
                    .map(|id| format!("0x{id:08X}"))
                    .unwrap_or_else(|| "—".into())
            ));
        }
        if let Some(note) = state.last_verify_note.as_ref() {
            lines.push(format!("最近校验  {note}"));
        }
        if let Some(receipt) = state.last_commit.as_ref() {
            lines.push(format!("最近保存  {}", receipt.summary()));
            lines.push(format!("保存详情  {}", receipt.detail));
        }
        if let Some(copy) = state.last_copy.as_ref() {
            lines.push(format!(
                "最近另存  {} · SHA256 {}",
                copy.target_path.display(),
                copy.output_sha256.chars().take(16).collect::<String>()
            ));
        }
        if let Some(pending) = state.pending_import.as_ref() {
            if let Some(archive) = pending.archive_path.as_ref() {
                lines.push(format!("导入副本  {}", archive.display()));
            }
        }
        lines.push(format!("工作区  {}", state.workspace.root().display()));
        lines.push(format!(
            "备份目录  {}",
            state.workspace.backups_dir().display()
        ));

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap_2()
            .p_3()
            .bg(rgb(CARD_BG))
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_between()
                    .child(div().text_sm().font_semibold().child("文件信息"))
                    .child(
                        Button::new("close-file-info")
                            .debug_selector(|| "close-file-info".into())
                            .label("返回装备库")
                            .ghost()
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.state.update(cx, |state, cx| {
                                    state.show_diagnostics = false;
                                    cx.notify();
                                });
                            })),
                    ),
            )
            .child(
                div()
                    .id("diagnostics-list")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .gap_1()
                    .children(
                        lines
                            .into_iter()
                            .map(|line| div().text_xs().text_color(rgb(MUTED)).child(line)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .text_color(rgb(OK))
                    .child("存档仅在本机处理；检查更新时会连接 GitHub。"),
            )
    }

    fn render_import_review(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let Some(pending) = state.pending_import.as_ref() else {
            return div();
        };
        let preview = &pending.preview;
        let issues: Vec<String> = preview
            .issues
            .iter()
            .take(8)
            .map(|issue| {
                format!(
                    "· 第 {} 行 · {} · {}",
                    issue.line,
                    match issue.severity {
                        loadout_domain::IssueSeverity::Error => "已拒绝",
                        loadout_domain::IssueSeverity::Warning => "注意",
                        loadout_domain::IssueSeverity::Info => "提示",
                    },
                    issue.message
                )
            })
            .collect();
        let ambiguous: Vec<(u32, String)> = preview
            .items
            .iter()
            .filter(|item| {
                matches!(
                    item.suggestion,
                    loadout_domain::SuggestedType::NeedsUserDecision
                )
            })
            .take(8)
            .map(|item| (item.id_u32, item.display_name.clone()))
            .collect();
        let header = format!(
            "装备目录预览 · {} · {} 项 · {} 条提示",
            preview.source_file_name,
            preview.items.len(),
            preview.issues.len()
        );

        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_4()
            .rounded_lg()
            .bg(rgb(CARD_BG))
            .border_2()
            .border_color(rgb(ACCENT))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().text_xs().text_color(rgb(ACCENT)).child("↓"))
                    .child(div().text_base().text_color(rgb(TEXT)).child(header)),
            )
            .children(
                issues
                    .into_iter()
                    .map(|line| div().text_xs().text_color(rgb(DANGER)).child(line)),
            )
            .when(!ambiguous.is_empty(), |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(rgb(MUTED))
                        .child("以下装备类型未知，导入后只能查看："),
                )
                .children(ambiguous.into_iter().map(|(id, name)| {
                    div()
                        .text_xs()
                        .text_color(rgb(MUTED))
                        .child(format!("· {name} · 0x{id:08X}"))
                }))
            })
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("import-apply")
                            .label("确认导入")
                            .primary()
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.commit_pending_import(cx);
                            })),
                    )
                    .child(Button::new("import-cancel").ghost().label("取消").on_click(
                        cx.listener(|view, _, _, cx| {
                            view.state.update(cx, |state, cx| {
                                state.pending_import = None;
                                state.status = StatusLine::info("已取消导入装备目录".to_string());
                                cx.notify();
                            });
                        }),
                    )),
            )
    }

    fn render_status(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let error = state.status.is_error;
        let color = if error { DANGER } else { MUTED };
        let has_length_mismatch = state.length_mismatch.is_some()
            || state
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.compatibility_warning.is_some());
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap_2()
            .px_4()
            .py_1()
            .bg(rgb(if error { DANGER_DIM } else { BG }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .text_color(rgb(color))
                    .child(state.status.text.clone()),
            )
            .when(has_length_mismatch, |this| {
                this.child(
                    Button::new("copy-length-diagnostic")
                        .debug_selector(|| "copy-length-diagnostic".into())
                        .label("复制诊断信息")
                        .ghost()
                        .on_click(cx.listener(|view, _, window, cx| {
                            if let Some(lines) = view.state.read(cx).length_diagnostic_lines() {
                                cx.write_to_clipboard(ClipboardItem::new_string(lines.join("\n")));
                                window.push_notification(
                                    Notification::new().message("已复制诊断信息"),
                                    cx,
                                );
                            }
                        })),
                )
            })
    }

    fn recommendations(&self, cx: &Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        div()
            .id("recommendations")
            .max_h(px(160.))
            .overflow_y_scroll()
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(ACCENT))
                    .child("推荐搭配 · 两种被动能否同时生效尚不确定"),
            )
            .children(RECOMMENDATIONS.iter().enumerate().map(
                |(index, &(name, reason, head, body))| {
                    let armor = |id| {
                        state
                            .catalog
                            .get_typed(id, ItemType::Armor)
                            .filter(|item| player_usable(item))
                    };
                    let preset = armor(head).zip(armor(body)).map(|(h, b)| {
                        loadout_domain::LoadoutPreset::from_intent(
                            format!("recommended_{index}"),
                            name,
                            &loadout_domain::LoadoutIntent {
                                head: SlotIntent::Set {
                                    item: AppState::item_ref(h),
                                },
                                body: SlotIntent::Set {
                                    item: AppState::item_ref(b),
                                },
                            },
                            "",
                        )
                    });
                    let summary = preset
                        .as_ref()
                        .map(|p| describe_preset_intent(p, &state.catalog))
                        .unwrap_or_else(|| "装备库缺少所需护甲，无法预览".to_string());
                    let blocked = if state.body_locked() {
                        Some("请先解锁身体")
                    } else if state.save_in_flight {
                        Some("正在保存，请稍候")
                    } else if !state.can_write() {
                        Some("请先打开可编辑的存档")
                    } else {
                        None
                    };
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .py_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(div().text_sm().child(format!("{name} · {reason}")))
                                .child(div().text_xs().text_color(rgb(MUTED)).child(summary)),
                        )
                        .child(
                            Button::new(SharedString::from(format!("recommend-{index}")))
                                .debug_selector(move || format!("recommend-{index}"))
                                .label("预览")
                                .disabled(blocked.is_some() || preset.is_none())
                                .tooltip(blocked.unwrap_or("预览配装，不保存存档"))
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    if let Some(preset) = preset.clone() {
                                        view.preview_preset(preset, cx);
                                    }
                                })),
                        )
                },
            ))
    }

    fn paste_loadout(&self, window: &mut Window, cx: &mut Context<Self>) {
        let code = cx
            .read_from_clipboard()
            .and_then(|c| c.text())
            .unwrap_or_default();
        let state = self.state.clone();
        let current = state.read(cx);
        let intent = match super::sharing::decode(&code, &current.catalog) {
            Ok(intent) => intent,
            Err(e) => {
                window.push_notification(Notification::new().message(e), cx);
                return;
            }
        };
        let preview = loadout_domain::LoadoutPreset::from_intent("share", "分享配装", &intent, "");
        let summary = describe_preset_intent(&preview, &current.catalog);
        window.open_dialog(cx, move |d, _, _| {
            let state = state.clone();
            let code = code.clone();
            d.title("预览分享配装")
                .child(summary.clone())
                .child("应用后可继续调整，保存后才会修改存档。")
                .footer(
                    DialogFooter::new().child(
                        DialogAction::new().child(
                            Button::new("ok")
                                .label("应用配装")
                                .debug_selector(|| "apply-loadout-code".into()),
                        ),
                    ),
                )
                .on_ok(move |_, window, cx| {
                    let result = state.update(cx, |s, cx| {
                        let mut next = super::sharing::decode(&code, &s.catalog)?;
                        if s.save_in_flight {
                            return Err("正在保存，请稍候");
                        }
                        if !s.can_write() {
                            return Err("请先打开可编辑的存档");
                        }
                        if s.body_locked() && next.body.target_id().is_some() {
                            return Err("请先解锁身体");
                        }
                        let draft = s.draft.as_mut().ok_or("请先打开存档")?;
                        if matches!(next.head, SlotIntent::Keep) {
                            next.head = draft.intent().head.clone();
                        }
                        if matches!(next.body, SlotIntent::Keep) {
                            next.body = draft.intent().body.clone();
                        }
                        draft.apply_intent(next, "导入分享配装");
                        s.refresh_diff();
                        cx.notify();
                        Ok(())
                    });
                    if let Err(e) = result {
                        window.push_notification(Notification::new().message(e), cx);
                        return false;
                    }
                    true
                })
        });
    }

    fn render_presets(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let dirty = state.is_dirty();
        let has_snapshot = state.snapshot.is_some();
        let rows: Vec<_> = state
            .presets
            .presets()
            .iter()
            .map(|preset| {
                (
                    preset.preset_id.clone(),
                    preset.name.clone(),
                    describe_preset_intent(preset, &state.catalog),
                )
            })
            .collect();
        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap_2()
            .p_3()
            .bg(rgb(CARD_BG))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_sm().font_semibold().child("预设"))
                    .child(
                        Button::new("recommended")
                            .debug_selector(|| "recommended".into())
                            .label(if self.show_recommended {
                                "返回我的预设"
                            } else {
                                "推荐搭配"
                            })
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.show_recommended = !view.show_recommended;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("copy-loadout-code")
                            .debug_selector(|| "copy-loadout-code".into())
                            .label("复制分享码")
                            .ghost()
                            .disabled(!dirty)
                            .on_click(cx.listener(|view, _, window, cx| {
                                let Some(draft) = view.state.read(cx).draft.as_ref() else {
                                    return;
                                };
                                let message = match super::sharing::encode(draft.intent()) {
                                    Ok(code) => {
                                        cx.write_to_clipboard(ClipboardItem::new_string(code));
                                        "已复制分享码"
                                    }
                                    Err(e) => e,
                                };
                                window.push_notification(Notification::new().message(message), cx);
                            })),
                    )
                    .child(
                        Button::new("paste-loadout-code")
                            .debug_selector(|| "paste-loadout-code".into())
                            .label("粘贴分享码")
                            .ghost()
                            .disabled(!has_snapshot)
                            .on_click(
                                cx.listener(|view, _, window, cx| view.paste_loadout(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("save-preset")
                            .debug_selector(|| "save-preset".into())
                            .label("保存为预设")
                            .ghost()
                            .disabled(!dirty || state.preset_error.is_some())
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.open_preset_dialog(window, cx);
                            })),
                    ),
            )
            .when(self.show_recommended, |this| {
                this.child(self.recommendations(cx))
            })
            .when(!self.show_recommended && rows.is_empty(), |this| {
                this.child(
                    div().text_xs().text_color(rgb(MUTED)).child(
                        state
                            .preset_error
                            .clone()
                            .unwrap_or_else(|| "选择装备后即可保存为预设。".into()),
                    ),
                )
            })
            .child(
                div()
                    .id("preset-list")
                    .flex()
                    .flex_col()
                    .max_h(px(120.0))
                    .overflow_y_scroll()
                    .children(rows.into_iter().filter(|_| !self.show_recommended).map(
                        |(id, name, summary)| {
                            let managing = self.managing_preset.as_ref() == Some(&id);
                            let manage_id = id.clone();
                            let selector = id.clone();
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .py_2()
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .min_w_0()
                                        .gap_1()
                                        .child(div().text_sm().child(name))
                                        .child(
                                            div().text_xs().text_color(rgb(MUTED)).child(summary),
                                        ),
                                )
                                .when(managing, |row| {
                                    row.children(
                                        [
                                            ("pin", "置顶", PresetEdit::Pin),
                                            ("rename", "重命名", PresetEdit::Rename),
                                            ("overwrite", "覆盖", PresetEdit::Overwrite),
                                            ("delete", "删除", PresetEdit::Delete),
                                        ]
                                        .into_iter()
                                        .map(
                                            |(key, label, edit)| {
                                                let target = id.clone();
                                                let selector = format!("{key}-{id}");
                                                Button::new(SharedString::from(selector.clone()))
                                                    .debug_selector(move || selector.clone())
                                                    .label(label)
                                                    .ghost()
                                                    .disabled(
                                                        edit == PresetEdit::Overwrite && !dirty,
                                                    )
                                                    .on_click(cx.listener(
                                                        move |view, _, window, cx| {
                                                            view.edit_preset(
                                                                target.clone(),
                                                                edit,
                                                                window,
                                                                cx,
                                                            )
                                                        },
                                                    ))
                                            },
                                        ),
                                    )
                                })
                                .child(
                                    Button::new(SharedString::from(format!("manage-{id}")))
                                        .debug_selector(move || format!("manage-{selector}"))
                                        .label(if managing { "收起" } else { "管理" })
                                        .ghost()
                                        .on_click(cx.listener(move |view, _, _, cx| {
                                            view.managing_preset =
                                                (!managing).then(|| manage_id.clone());
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!("apply-{id}")))
                                        .label("应用")
                                        .disabled(!has_snapshot)
                                        .on_click(cx.listener(move |view, _, _, cx| {
                                            view.apply_preset(&id, cx);
                                        })),
                                )
                        },
                    )),
            )
    }
}

impl Render for WorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (show_diagnostics, has_import) = {
            let state = self.state.read(cx);
            (state.show_diagnostics, state.pending_import.is_some())
        };
        let swap_disabled = self.state.read(cx).swapped_intent().err();
        let dialogs = Root::render_dialog_layer(window, cx);
        let sheets = Root::render_sheet_layer(window, cx);
        let notifications = Root::render_notification_layer(window, cx);
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .child(self.render_header(cx))
            .child(self.render_toolbar(cx))
            .child(self.render_update_banner(cx))
            .child(
                div()
                    .id("main-scroll")
                    .debug_selector(|| "main-scroll-viewport".into())
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .child(
                        div()
                            .debug_selector(|| "main-scroll-anchor".into())
                            .flex()
                            .flex_shrink_0()
                            .gap_3()
                            .items_stretch()
                            .child(self.render_slot_card(TargetSlot::Head, cx))
                            .child(
                                div().flex().items_center().child(
                                    Button::new("swap-armor")
                                        .debug_selector(|| "swap-armor".into())
                                        .label("互换")
                                        .disabled(swap_disabled.is_some())
                                        .tooltip(swap_disabled.unwrap_or("互换头部和身体护甲"))
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.state.update(cx, |state, cx| {
                                                if let Ok(intent) = state.swapped_intent() {
                                                    if let Some(draft) = state.draft.as_mut() {
                                                        draft.apply_intent(intent, "互换双甲");
                                                        state.refresh_diff();
                                                        cx.notify();
                                                    }
                                                }
                                            });
                                        })),
                                ),
                            )
                            .child(self.render_slot_card(TargetSlot::Body, cx)),
                    )
                    .when_some(self.state.read(cx).shared_passives(), |this, names| {
                        this.child(
                            div()
                                .debug_selector(|| "shared-passive".into())
                                .text_sm()
                                .text_color(rgb(ACCENT))
                                .child(format!("相同被动：{names}，能否叠加仍未知。")),
                        )
                    })
                    .when(self.show_presets, |this| {
                        this.child(self.render_presets(cx))
                    })
                    .when(has_import, |this| {
                        this.child(
                            div()
                                .id("import-review-scroll")
                                .max_h(px(180.0))
                                .overflow_y_scroll()
                                .child(self.render_import_review(cx)),
                        )
                    })
                    .when(!show_diagnostics, |this| {
                        this.child(self.render_browser(cx))
                    })
                    .when(show_diagnostics, |this| {
                        this.child(self.render_diagnostics(cx))
                    }),
            )
            .child(self.render_diff_bar(cx))
            .child(self.render_status(cx))
            .children(dialogs)
            .children(sheets)
            .children(notifications)
    }
}

/// Display name with a fallback for unnamed entries.
fn display_name(item: &loadout_domain::Item) -> String {
    if item.display_name.trim().is_empty() {
        "（未命名护甲）".to_string()
    } else {
        item.display_name.clone()
    }
}

/// Describe a preset's stored intent for the list.
fn describe_preset_intent(
    preset: &loadout_domain::LoadoutPreset,
    catalog: &loadout_domain::Catalog,
) -> String {
    let slot = |intent: &SlotIntent| match intent {
        SlotIntent::Keep => "不更换".to_string(),
        SlotIntent::Set { item } => match catalog.get(&item.item_key) {
            Some(entry) if !entry.metadata.display_tags().is_empty() => format!(
                "{}（{}）",
                entry.label(),
                passive_labels(entry.metadata.display_tags())
            ),
            _ => item.label(),
        },
    };
    format!(
        "头部：{} · 身体：{}",
        slot(&preset.head),
        slot(&preset.body)
    )
}
