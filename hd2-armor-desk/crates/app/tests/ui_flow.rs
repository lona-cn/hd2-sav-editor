//! UI interaction tests.
//!
//! These build the real `WorkspaceView` inside GPUI's headless test app and
//! dispatch real pointer and wheel events at rendered elements, so the view's
//! click and scroll handlers are exercised rather than assumed to work.
//!
//! Scope note: this file covers view state transitions (slot selection, body
//! lock, button enablement, watcher toggling, never writing to a watched file)
//! and nested browser scrolling. File dialogs and the save transaction are
//! covered by the `local_io` integration tests, which drive the same functions
//! without a window.

use std::path::{Path, PathBuf};

use gpui_kit::component::WindowExt as _;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    point, px, size, AppContext as _, Modifiers, MouseButton, Pixels, ScrollDelta,
    ScrollWheelEvent, TestAppContext, VisualTestContext,
};
use hd2_armor_desk::ui::{configure_theme, state::AppState, WorkspaceView};

use loadout_domain::{Catalog, Classification, Item, ItemRef, ItemType};
use local_io::Workspace;
use sav_codec::{fields, SaveImage};

/// A per-test scratch workspace, never the executable's real `workspace` directory.
///
/// Each test gets its own directory: the tests run in parallel and several of
/// them create backups, so a shared root would leak state between them.
static SCRATCH_SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static LEGAL_ACKNOWLEDGED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn acknowledge_without_registry() -> std::io::Result<()> {
    LEGAL_ACKNOWLEDGED.store(true, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

fn scratch_root() -> PathBuf {
    let seq = SCRATCH_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "hd2-armor-desk-ui-tests/{}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&root);
    root
}

/// `HD2_ARMOR_DESK_WORKSPACE` is process-global, so redirected tests must not overlap.
///
/// Holding this for the whole test body is what makes the redirect sound; the
/// tests themselves are fast, so serializing them costs nothing.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Point the app at a private scratch workspace for the duration of one test.
///
/// Production uses `<executable directory>\workspace`; tests set the explicit
/// override before constructing the view so they never touch build artifacts.
struct ScratchEnv {
    previous_workspace: Option<std::ffi::OsString>,
    previous_steam_library: Option<String>,
    root: PathBuf,
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl ScratchEnv {
    fn install() -> ScratchEnv {
        let guard = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous_workspace = std::env::var_os("HD2_ARMOR_DESK_WORKSPACE");
        let previous_steam_library = std::env::var("STEAM_LIBRARY").ok();
        let root = scratch_root();
        // SAFETY: `ENV_LOCK` is held for this test's whole body, so no other
        // test reads or writes these variables concurrently.
        unsafe { std::env::set_var("HD2_ARMOR_DESK_WORKSPACE", &root) };
        ScratchEnv {
            previous_workspace,
            previous_steam_library,
            root,
            _guard: guard,
        }
    }

    /// The workspace root this test is using.
    fn root(&self) -> &Path {
        &self.root
    }
}

impl Drop for ScratchEnv {
    fn drop(&mut self) {
        match self.previous_workspace.take() {
            Some(value) => unsafe { std::env::set_var("HD2_ARMOR_DESK_WORKSPACE", value) },
            None => unsafe { std::env::remove_var("HD2_ARMOR_DESK_WORKSPACE") },
        }
        match self.previous_steam_library.take() {
            Some(value) => unsafe { std::env::set_var("STEAM_LIBRARY", value) },
            None => unsafe { std::env::remove_var("STEAM_LIBRARY") },
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("tests/fixtures")
        .join(name)
}

/// Build the workspace view in a headless test window.
///
/// This mirrors `main` exactly: `gpui_kit::init` installs the component theme
/// and asset source, and the view is wrapped in `Root`, which owns the dialog
/// and notification overlay layers. Without `Root` the first `open_dialog` call
/// panics, so testing it any other way would not exercise the real window.
fn build(cx: &mut TestAppContext) -> (gpui_kit::Entity<WorkspaceView>, VisualTestContext) {
    build_with_legal_state(cx, true)
}

fn build_with_legal_state(
    cx: &mut TestAppContext,
    acknowledged: bool,
) -> (gpui_kit::Entity<WorkspaceView>, VisualTestContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        configure_theme(cx);
        // Dialogs animate in by default; settling on the first frame keeps the
        // tests deterministic without asserting anything about motion.
        cx.set_reduce_motion(true);
    });
    let mut view: Option<gpui_kit::Entity<WorkspaceView>> = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let workspace = cx.new(|cx| {
            WorkspaceView::new_with_legal_acknowledgement(
                window,
                cx,
                acknowledged,
                acknowledge_without_registry,
            )
        });
        view = Some(workspace.clone());
        gpui_kit::component::Root::new(workspace, window, cx)
    });
    let view = view.expect("窗口构建时应当建立 WorkspaceView");
    let cx = cx.to_owned();
    cx.run_until_parked();
    (view, cx)
}

/// Open a fixture and wait for the background decode to land.
fn open(view: &gpui_kit::Entity<WorkspaceView>, cx: &mut VisualTestContext, name: &str) {
    let path = fixture(name);
    cx.update(|_, cx| {
        view.update(cx, |view, cx| view.open_initial_path(path, cx));
    });
    cx.run_until_parked();
}

/// Paint one frame so layout facts reflect the latest state.
///
/// `debug_bounds` reads the last *painted* frame; a state change alone does not
/// populate it, so every layout assertion and click goes through here first.
fn render(cx: &mut VisualTestContext) {
    cx.update(|window, cx| window.render_frame(cx));
}

/// Click the element registered under `selector`.
fn click(cx: &mut VisualTestContext, selector: &'static str) {
    render(cx);
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("element {selector} was not rendered"));
    let center = point(
        bounds.origin.x + bounds.size.width / 2.0,
        bounds.origin.y + bounds.size.height / 2.0,
    );
    cx.simulate_mouse_move(center, None, Modifiers::default());
    cx.simulate_click(center, Modifiers::default());
    cx.run_until_parked();
}

/// Dispatch a downward wheel event through GPUI's real event path.
fn scroll_wheel(cx: &mut VisualTestContext, position: gpui_kit::Point<Pixels>, delta_y: f32) {
    cx.simulate_mouse_move(position, None, Modifiers::default());
    cx.simulate_event(ScrollWheelEvent {
        position,
        delta: ScrollDelta::Pixels(point(px(0.0), px(delta_y))),
        ..Default::default()
    });
    cx.run_until_parked();
}

#[gpui_kit::test]
fn opening_a_save_populates_both_slot_cards(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");

    let (head, body, writable) = cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        let snapshot = state.snapshot.as_ref().expect("存档应已解码");
        (snapshot.head_id(), snapshot.body_id(), snapshot.writable)
    });

    // Values from tests/fixtures/manifest.json for valid_baseline.bin.
    assert_eq!(head, Some(0x0568_48E9), "头部槽位应读出存档中的 ID");
    assert_eq!(body, Some(0xD346_1392), "身体槽位应读出存档中的 ID");
    assert!(writable, "合成基线是可写布局");

    // Both slot cards and the browser must be laid out.
    render(&mut cx);
    assert!(cx.debug_bounds("card-head").is_some(), "头部卡片应渲染");
    assert!(cx.debug_bounds("card-body").is_some(), "身体卡片应渲染");
    assert!(cx.debug_bounds("action-commit").is_some(), "写回按钮应渲染");
    assert!(cx.debug_bounds("action-undo").is_some(), "撤销按钮应渲染");
}

#[gpui_kit::test]
fn issue_3_collected_body_armor_can_be_selected_for_the_head_slot(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");

    cx.update(|_, cx| {
        view.update(cx, |view, cx| {
            view.state().update(cx, |state, cx| {
                state.head_query = "0x01C2A674".to_string();
                cx.notify();
            });
        });
    });
    cx.simulate_resize(size(px(1280.0), px(1800.0)));
    click(&mut cx, "pick-armor:0x01C2A674");

    let (selected, status) = cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        (state.head_item_key(), state.status.clone())
    });
    assert_eq!(selected.as_deref(), Some("armor:0x01C2A674"));
    render(&mut cx);
    assert!(cx.debug_bounds("head-passive-armor:0x01C2A674").is_some());
    assert!(
        !status.is_error,
        "目录中的护甲应可被普通模式选择：{status:?}"
    );
}

#[gpui_kit::test]
fn issue_4_warns_only_while_passives_overlap(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");
    render(&mut cx);
    assert!(cx.debug_bounds("shared-passive").is_none());
    click(&mut cx, "action-copy-body-id-to-head");
    render(&mut cx);
    assert!(cx.debug_bounds("shared-passive").is_some());
    click(&mut cx, "action-undo");
    render(&mut cx);
    assert!(cx.debug_bounds("shared-passive").is_none());
}

#[gpui_kit::test]
fn issue_6_swap_is_atomic_and_respects_body_lock(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");
    cx.update(|_, cx| {
        view.read(cx).state().clone().update(cx, |state, cx| {
            state.head_query = "0x01C2A674".into();
            cx.notify();
        })
    });
    click(&mut cx, "pick-armor:0x01C2A674");
    let slots = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| {
            let state = view.read(cx).state().read(cx);
            (state.head_item_key(), state.body_item_key())
        })
    };
    let before = slots(&mut cx);
    click(&mut cx, "swap-armor");
    assert_eq!(
        slots(&mut cx),
        (
            Some("armor:0xD3461392".into()),
            Some("armor:0x01C2A674".into())
        )
    );
    click(&mut cx, "action-undo");
    assert_eq!(slots(&mut cx), before);
    click(&mut cx, "toggle-body-lock");
    click(&mut cx, "swap-armor");
    assert_eq!(slots(&mut cx), before);
}

#[gpui_kit::test]
fn body_id_copy_sets_unrecorded_body_id_as_head(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");

    // The saved body ID is not represented in the catalog.
    cx.update(|_, cx| {
        view.update(cx, |view, cx| {
            view.state().update(cx, |state, cx| {
                state.catalog = Catalog::default();
                cx.notify();
            });
        });
    });
    click(&mut cx, "action-copy-body-id-to-head");

    let (head_id, body_id, head_type, catalog_empty, status) = cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        let intent = state.draft.as_ref().unwrap().intent();
        (
            intent.head.target_id(),
            intent.body.target_id(),
            intent.head_item_type(),
            state.catalog.items().is_empty(),
            state.status.clone(),
        )
    });
    assert!(catalog_empty, "无目录记录仍应能直接设定头部 ID");
    assert_eq!(head_id, Some(0xD346_1392));
    assert_eq!(body_id, None, "复制操作不应改动身体槽位草稿");
    assert_eq!(head_type, Some(ItemType::Armor));
    assert!(!status.is_error, "设置失败：{status:?}");

    // A pending body choice is the current body ID and takes precedence over disk.
    let pending_body_id = 0xAABB_CCDD;
    cx.update(|_, cx| {
        view.update(cx, |view, cx| {
            view.state().update(cx, |state, cx| {
                state
                    .draft
                    .as_mut()
                    .unwrap()
                    .set_body(
                        ItemRef {
                            item_key: format!("armor:0x{pending_body_id:08X}"),
                            id_u32: pending_body_id,
                            item_type: ItemType::Armor,
                            label_snapshot: "目录外身体护甲".into(),
                        },
                        "选择目录外护甲",
                    )
                    .unwrap();
                state.refresh_diff();
                cx.notify();
            });
        });
    });
    click(&mut cx, "action-copy-body-id-to-head");

    let (head_id, body_id) = cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        let intent = state.draft.as_ref().unwrap().intent();
        (intent.head.target_id(), intent.body.target_id())
    });
    assert_eq!(head_id, Some(pending_body_id));
    assert_eq!(body_id, Some(pending_body_id), "身体槽位的待选值应保持不变");
}

#[gpui_kit::test]
fn risk_write_rebases_the_head_choice_onto_the_games_new_body_value(cx: &mut TestAppContext) {
    let env = ScratchEnv::install();
    let live = env.root().join("risk_write.sav");
    std::fs::copy(fixture("valid_baseline.bin"), &live).unwrap();

    let (view, mut cx) = build(cx);
    cx.update(|_, cx| {
        view.update(cx, |view, cx| view.open_initial_path(live.clone(), cx));
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        view.update(cx, |view, cx| {
            view.state().update(cx, |state, cx| {
                state.head_query = "0x01C2A674".to_string();
                cx.notify();
            });
        });
    });
    cx.simulate_resize(size(px(1280.0), px(1800.0)));
    click(&mut cx, "pick-armor:0x01C2A674");

    // The game changes body armor after this draft was created.
    std::fs::copy(fixture("valid_body_b01.bin"), &live).unwrap();
    click(&mut cx, "action-commit");
    assert!(
        cx.update(|window, cx| window.has_active_dialog(cx)),
        "写回应先显示模式确认"
    );
    click(&mut cx, "action-force-latest");

    let (verified, dirty, busy) = cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        (
            state
                .last_commit
                .as_ref()
                .map(|receipt| receipt.is_verified())
                .unwrap_or(false),
            state.is_dirty(),
            state.save_in_flight,
        )
    });
    assert!(verified, "风险写入应完成回读校验");
    assert!(!dirty, "成功写回后草稿应变为干净");
    assert!(!busy, "写回任务应结束");

    let written = SaveImage::decode(std::fs::read(&live).unwrap()).unwrap();
    assert_eq!(
        written.read_u32(fields::HEAD).unwrap(),
        0x01C2_A674,
        "用户选择的头部护甲必须写入"
    );
    assert_eq!(
        written.read_u32(fields::BODY).unwrap(),
        0x61B3_1723,
        "游戏刚切换的身体护甲必须保留"
    );
}

#[gpui_kit::test]
fn safe_write_mouse_click_commits_the_selected_armor(cx: &mut TestAppContext) {
    let env = ScratchEnv::install();
    let live = env.root().join("safe_write.sav");
    std::fs::copy(fixture("valid_baseline.bin"), &live).unwrap();

    let (view, mut cx) = build(cx);
    cx.update(|_, cx| {
        view.update(cx, |view, cx| view.open_initial_path(live.clone(), cx));
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        view.update(cx, |view, cx| {
            view.state().update(cx, |state, cx| {
                state.head_query = "0x01C2A674".to_string();
                cx.notify();
            });
        });
    });
    cx.simulate_resize(size(px(1280.0), px(1800.0)));
    click(&mut cx, "pick-armor:0x01C2A674");
    click(&mut cx, "action-commit");
    assert!(
        cx.update(|window, cx| window.has_active_dialog(cx)),
        "写回应先显示模式确认"
    );

    click(&mut cx, "action-safe-write");

    let (verified, backup_path, dirty, busy) = cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        let receipt = state.last_commit.as_ref();
        (
            receipt
                .map(|receipt| receipt.is_verified())
                .unwrap_or(false),
            receipt.and_then(|receipt| receipt.backup_path.clone()),
            state.is_dirty(),
            state.save_in_flight,
        )
    });
    assert!(verified, "安全写回应完成回读校验");
    assert!(
        backup_path.as_ref().is_some_and(|path| path.is_file()),
        "安全写回应先生成独立备份"
    );
    assert!(!dirty, "成功安全写回后草稿应变为干净");
    assert!(!busy, "安全写回任务应结束");

    let written = SaveImage::decode(std::fs::read(&live).unwrap()).unwrap();
    assert_eq!(
        written.read_u32(fields::HEAD).unwrap(),
        0x01C2_A674,
        "鼠标确认的安全写回必须写入用户选择的头部护甲"
    );
    assert_eq!(
        written.read_u32(fields::BODY).unwrap(),
        0xD346_1392,
        "安全写回必须保留未编辑的身体槽位"
    );
}

#[gpui_kit::test]
fn reopening_the_same_save_completes_instead_of_stalling(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");
    open(&view, &mut cx, "valid_baseline.bin");

    let status = cx.update(|_, cx| view.read(cx).state().read(cx).status.text.clone());
    assert!(
        status.starts_with("已打开"),
        "same-path reload must complete; got {status:?}"
    );
}

#[gpui_kit::test]
fn steam_discovery_populates_the_first_dialog_it_opens(cx: &mut TestAppContext) {
    let env = ScratchEnv::install();
    let steam = env.root().join("Steam");
    let save = steam
        .join("userdata")
        .join("123456")
        .join("553850")
        .join("remote")
        .join("testament_new.sav");
    std::fs::create_dir_all(save.parent().unwrap()).unwrap();
    std::fs::copy(fixture("valid_baseline.bin"), &save).unwrap();
    // SAFETY: ScratchEnv holds ENV_LOCK until the test ends.
    unsafe { std::env::set_var("STEAM_LIBRARY", &steam) };

    let (view, mut cx) = build(cx);
    render(&mut cx);
    cx.update(|window, cx| window.click("discover", cx));
    cx.run_until_parked();
    assert!(
        cx.update(|window, cx| window.has_active_dialog(cx)),
        "discovery must open a dialog on the first click"
    );

    let candidate_index = cx.update(|_, cx| {
        view.read(cx)
            .state()
            .read(cx)
            .candidates
            .iter()
            .position(|candidate| candidate.path == save)
    });
    let candidate_index = candidate_index.expect("the configured Steam library should be found");
    render(&mut cx);
    let selector = match candidate_index {
        0 => "open-cand-0",
        1 => "open-cand-1",
        2 => "open-cand-2",
        other => panic!("unexpected candidate index {other}"),
    };
    cx.update(|window, cx| window.click(selector, cx));
    cx.run_until_parked();
    let opened = cx.update(|_, cx| {
        view.read(cx)
            .state()
            .read(cx)
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.path == save.display().to_string())
            .unwrap_or(false)
    });
    assert!(
        opened,
        "the first dialog must open its discovered candidate"
    );
}

#[gpui_kit::test]
fn body_starts_unlocked_and_can_be_locked_without_writing(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");

    // Opening a save creates a clean draft with both armor slots editable.
    let (has_draft, dirty, body_locked) = cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        (
            state.draft.is_some(),
            state.is_dirty(),
            state.draft.as_ref().map(|draft| draft.body_locked()),
        )
    });
    assert!(has_draft, "打开存档后应建立草稿");
    assert!(!dirty, "刚打开存档不应有改动");
    assert_eq!(body_locked, Some(false), "身体必须默认解锁");

    // Locking is still available as an explicit protection and must not write.
    click(&mut cx, "toggle-body-lock");

    let (locked_now, dirty, in_flight) = cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        (
            state.draft.as_ref().map(|draft| draft.body_locked()),
            state.is_dirty(),
            state.save_in_flight,
        )
    });
    assert_eq!(locked_now, Some(true), "点击后身体应锁定");
    assert!(
        !dirty,
        "只锁定不改值：身体仍是存档中的值，不应产生需要写回的改动"
    );
    assert!(!in_flight, "锁定身体绝不能触发写回");
}

#[gpui_kit::test]
fn selecting_the_body_slot_then_the_head_slot_moves_the_target(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");

    let initial = cx.update(|_, cx| view.read(cx).state().read(cx).target_slot);
    assert_eq!(
        initial,
        hd2_armor_desk::ui::state::TargetSlot::Head,
        "默认应在头部槽位选择"
    );

    click(&mut cx, "card-body");
    let after = cx.update(|_, cx| view.read(cx).state().read(cx).target_slot);
    assert_eq!(
        after,
        hd2_armor_desk::ui::state::TargetSlot::Body,
        "点击身体卡片后应切换选择目标"
    );

    click(&mut cx, "card-head");
    let back = cx.update(|_, cx| view.read(cx).state().read(cx).target_slot);
    assert_eq!(
        back,
        hd2_armor_desk::ui::state::TargetSlot::Head,
        "点击头部卡片后应切回头部"
    );
}

#[gpui_kit::test]
fn a_clean_draft_keeps_write_back_disabled(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");

    // Clicking 写回 with no changes must not start a commit.
    click(&mut cx, "action-commit");

    let (in_flight, last_commit) = cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        (state.save_in_flight, state.last_commit.is_some())
    });
    assert!(!in_flight, "无改动时不应启动写回任务");
    assert!(!last_commit, "无改动时不应产生写回记录");
}

#[gpui_kit::test]
fn the_watcher_toggle_flips_and_never_touches_the_file(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);

    // Watch a copy: the watcher must not modify what it watches.
    let watched = _env.root().join("watch_copy.bin");
    std::fs::copy(fixture("valid_baseline.bin"), &watched).unwrap();
    let before = std::fs::read(&watched).unwrap();

    cx.update(|_, cx| {
        view.update(cx, |view, cx| view.open_initial_path(watched.clone(), cx));
    });
    cx.run_until_parked();

    click(&mut cx, "toolbar-tools");
    click(&mut cx, "toolbar-watch");
    let watching = cx.update(|_, cx| view.read(cx).state().read(cx).watching);
    assert!(watching, "点击后应开始监视");

    click(&mut cx, "toolbar-watch");
    let stopped = cx.update(|_, cx| view.read(cx).state().read(cx).watching);
    assert!(!stopped, "再次点击应停止监视");

    assert_eq!(
        std::fs::read(&watched).unwrap(),
        before,
        "只读监视绝不能改动被监视的文件"
    );
}

#[gpui_kit::test]
fn an_unknown_layout_offers_no_write_back(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "unknown_layout_valid.bin");

    let (writable, reason) = cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        let snapshot = state.snapshot.as_ref().expect("存档应已解码");
        (snapshot.writable, snapshot.readonly_reason.clone())
    });
    assert!(!writable, "unknown-layout 必须是只读的");
    assert!(reason.is_some(), "只读必须给出理由");

    // Clicking write-back on a read-only document must not start a task.
    click(&mut cx, "action-commit");
    let in_flight = cx.update(|_, cx| view.read(cx).state().read(cx).save_in_flight);
    assert!(!in_flight, "只读文档绝不能启动写回");
}

#[gpui_kit::test]
fn a_length_mismatch_can_be_copied_without_opening_the_save(cx: &mut TestAppContext) {
    let env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    let mut raw = std::fs::read(fixture("valid_baseline.bin")).unwrap();
    raw[0x14..0x18].copy_from_slice(&572_089u32.to_le_bytes());
    raw[0x1C..0x24].copy_from_slice(&572_089u64.to_le_bytes());
    let crc = sav_codec::crc32(&raw[0x10..]);
    raw[0x0C..0x10].copy_from_slice(&crc.to_le_bytes());
    let path = env.root().join("private-path.sav");
    std::fs::write(&path, &raw).unwrap();
    cx.update(|_, cx| {
        view.update(cx, |view, cx| view.open_initial_path(path.clone(), cx));
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        assert!(state.snapshot.is_none());
        assert!(state.draft.is_none());
        assert!(!state.can_write());
        assert!(state.status.is_error);
    });
    click(&mut cx, "copy-length-diagnostic");
    let text = cx.read_from_clipboard().unwrap().text().unwrap();
    assert!(text.contains("外层逻辑长度：572089"));
    assert!(text.contains("正文头部长度值（0x08）：572088"));
    assert!(text.contains("+1 字节"));
    assert!(text.contains("060100003EEACEA6B8BA0800"));
    assert!(text.contains("内层校验：不匹配"));
    assert!(!text.contains("private-path"));
    assert_eq!(std::fs::read(&path).unwrap(), raw);

    open(&view, &mut cx, "valid_baseline.bin");
    render(&mut cx);
    assert!(cx.debug_bounds("copy-length-diagnostic").is_none());
    assert!(cx.update(|_, cx| view.read(cx).state().read(cx).can_write()));
}

#[gpui_kit::test]
fn a_compatible_length_mismatch_can_be_edited_and_written_with_backup(cx: &mut TestAppContext) {
    let env = ScratchEnv::install();
    let live = env.root().join("compatible.sav");
    let baseline =
        SaveImage::decode(std::fs::read(fixture("valid_baseline.bin")).unwrap()).unwrap();
    let mut payload = baseline.payload().to_vec();
    payload.push(0); // Include one zero byte from the original LZ4 padding in the outer extent.
    let checksum = sav_codec::inner_checksum(&payload);
    payload[12..16].copy_from_slice(&checksum.to_le_bytes());

    // Replace only the first block with a valid literal-only raw LZ4 block.
    let size = sav_codec::BLOCK_SIZE;
    let old_first_block = baseline.compressed_block_lengths()[0];
    let mut block = vec![0xF0];
    block.extend(std::iter::repeat_n(255, (size - 15) / 255));
    block.push(((size - 15) % 255) as u8);
    block.extend_from_slice(&payload[..size]);
    let mut original = baseline.raw()[..0x24].to_vec();
    original.extend_from_slice(&(block.len() as u32).to_le_bytes());
    original.extend_from_slice(&block);
    original.extend_from_slice(&baseline.raw()[0x28 + old_first_block..]);
    let stored_size = (original.len() - 0x1C) as u32;
    original[0x10..0x14].copy_from_slice(&stored_size.to_le_bytes());
    original[0x14..0x18].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    original[0x1C..0x24].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    let crc = sav_codec::crc32(&original[0x10..]);
    original[0x0C..0x10].copy_from_slice(&crc.to_le_bytes());
    std::fs::write(&live, &original).unwrap();

    let (view, mut cx) = build(cx);
    cx.update(|_, cx| view.update(cx, |view, cx| view.open_initial_path(live.clone(), cx)));
    cx.run_until_parked();
    assert!(cx.update(|_, cx| view.read(cx).state().read(cx).can_write()));
    click(&mut cx, "copy-length-diagnostic");
    assert!(cx
        .read_from_clipboard()
        .unwrap()
        .text()
        .unwrap()
        .contains("+1 字节"));
    click(&mut cx, "action-copy-body-id-to-head");

    let prepared = cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        let snapshot = state.snapshot.as_ref().unwrap();
        let diff = state.diff.as_ref().unwrap();
        let image = SaveImage::decode(original.clone()).unwrap();
        local_io::prepare_commit(&live, snapshot, &image, &diff.patches, diff, 0).unwrap()
    });
    let backups = env.root().join("force-test-backups");
    assert!(matches!(
        local_io::commit_to_source_force_latest(&prepared, &backups),
        Err(local_io::CommitError::CompatibilityRequiresReview)
    ));
    assert!(!backups.exists());
    assert_eq!(std::fs::read(&live).unwrap(), original);

    click(&mut cx, "action-commit");
    render(&mut cx);
    assert!(cx.debug_bounds("action-force-latest").is_none());
    click(&mut cx, "action-safe-write");
    let backup = cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        let receipt = state.last_commit.as_ref().unwrap();
        assert!(receipt.is_verified());
        assert!(state
            .snapshot
            .as_ref()
            .unwrap()
            .compatibility_warning
            .is_some());
        receipt.backup_path.clone().unwrap()
    });
    assert_eq!(std::fs::read(backup).unwrap(), original);
    let result = SaveImage::decode(std::fs::read(&live).unwrap()).unwrap();
    assert_eq!(result.compatibility_warning().unwrap().stored, 572_088);
    assert_eq!(result.logical_size(), 572_089);
    assert_eq!(result.read_u32(fields::HEAD).unwrap(), 0xD346_1392);
    assert_eq!(result.read_u32(fields::BODY).unwrap(), 0xD346_1392);
}

#[gpui_kit::test]
fn an_empty_catalog_never_claims_a_type_for_the_head_slot(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    // valid_head_armor.bin carries a body-armor ID in the head slot.
    open(&view, &mut cx, "valid_head_armor.bin");

    let (head, claimed) = cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        (
            state
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.head_id()),
            state.head_is_armor_in_helmet_slot(),
        )
    });
    assert_eq!(head, Some(0xD346_1392));
    assert!(!claimed, "目录为空时不能断言头部是身体护甲，只能显示未知");
}

#[gpui_kit::test]
fn restore_is_reachable_and_whole_file_scoped(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");

    // The whole-file restore is a distinct, reachable action. It must not be
    // confused with the card's head-only "恢复普通头盔" button.
    click(&mut cx, "toolbar-tools");
    assert!(
        cx.debug_bounds("toolbar-restore").is_some(),
        "恢复整份备份按钮应存在"
    );

    // Opening the dialog with no backups must not start a task or touch disk.
    let save_path = fixture("valid_baseline.bin");
    let before = std::fs::read(&save_path).unwrap();
    click(&mut cx, "toolbar-restore");

    let (in_flight, backup_count) = cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        (state.save_in_flight, state.workspace.list_backups().len())
    });
    assert!(!in_flight, "仅打开恢复对话框不应启动恢复任务");
    assert_eq!(backup_count, 0, "scratch 工作区不应有备份");
    assert_eq!(
        std::fs::read(&save_path).unwrap(),
        before,
        "打开恢复对话框绝不能改动源文件"
    );
}

#[gpui_kit::test]
fn whole_file_restore_targets_the_diagnosed_file_not_the_previous_snapshot(
    cx: &mut TestAppContext,
) {
    let env = ScratchEnv::install();
    let previous = env.root().join("previous.sav");
    let rejected = env.root().join("rejected.sav");
    let previous_bytes = std::fs::read(fixture("valid_baseline.bin")).unwrap();
    std::fs::write(&previous, &previous_bytes).unwrap();
    let mut rejected_bytes = previous_bytes.clone();
    rejected_bytes[0x14..0x18].copy_from_slice(&572_089u32.to_le_bytes());
    rejected_bytes[0x1C..0x24].copy_from_slice(&572_089u64.to_le_bytes());
    let crc = sav_codec::crc32(&rejected_bytes[0x10..]);
    rejected_bytes[0x0C..0x10].copy_from_slice(&crc.to_le_bytes());
    std::fs::write(&rejected, &rejected_bytes).unwrap();

    let (view, mut cx) = build(cx);
    for path in [&previous, &rejected] {
        cx.update(|_, cx| view.update(cx, |view, cx| view.open_initial_path(path.clone(), cx)));
        cx.run_until_parked();
    }
    let backup_root = cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        // A failed open may retain the older draft, but it is not the restore target.
        assert_eq!(Path::new(&state.snapshot.as_ref().unwrap().path), previous);
        assert!(state.length_mismatch.is_some());
        assert!(!state.can_write());
        state.workspace.backups_dir()
    });
    std::fs::create_dir_all(&backup_root).unwrap();
    let backup = std::fs::read(fixture("valid_head_armor.bin")).unwrap();
    std::fs::write(backup_root.join("known_backup.sav"), &backup).unwrap();

    click(&mut cx, "toolbar-tools");
    click(&mut cx, "toolbar-restore");
    click(&mut cx, "restore-known_backup.sav");

    assert_eq!(std::fs::read(&previous).unwrap(), previous_bytes);
    assert_eq!(std::fs::read(&rejected).unwrap(), backup);
    cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        let receipt = state.last_commit.as_ref().unwrap();
        assert!(receipt.is_verified());
        assert_eq!(
            std::fs::read(receipt.backup_path.as_ref().unwrap()).unwrap(),
            rejected_bytes
        );
        let snapshot = state.snapshot.as_ref().unwrap();
        assert_eq!(Path::new(&snapshot.path), rejected.canonicalize().unwrap());
        assert_eq!(snapshot.raw, backup);
        assert!(state.length_mismatch.is_none());
        assert!(state.can_write());
    });
}

#[gpui_kit::test]
fn recording_a_restore_rebuilds_the_document_from_disk(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);

    // A copy we are allowed to overwrite, seeded with the baseline save.
    let live = _env.root().join("restore_live.bin");
    std::fs::copy(fixture("valid_baseline.bin"), &live).unwrap();

    cx.update(|_, cx| {
        view.update(cx, |view, cx| view.open_initial_path(live.clone(), cx));
    });
    cx.run_until_parked();

    let (head_before, sha_before) = cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        let snapshot = state.snapshot.as_ref().expect("应已打开");
        (snapshot.head_id(), snapshot.sha256.clone())
    });
    assert_eq!(head_before, Some(0x0568_48E9), "初始头部 ID");

    // A backup holding a different save. `restore_backup` itself is covered by
    // the local_io transaction tests; this test is about the UI layer's
    // `record_restore` rebuilding the open document from what is now on disk.
    let backup_root = cx.update(|_, cx| view.read(cx).state().read(cx).workspace.backups_dir());
    std::fs::create_dir_all(&backup_root).unwrap();
    let backup = backup_root.join("known_backup.sav");
    std::fs::copy(fixture("valid_head_armor.bin"), &backup).unwrap();

    let receipt = local_io::restore_backup(&backup, &live, &backup_root).expect("恢复应当成功");

    // The restored file must be the backup byte for byte, and a copy of what it
    // replaced must have been kept.
    assert_eq!(
        std::fs::read(&live).unwrap(),
        std::fs::read(&backup).unwrap(),
        "恢复后源文件应与备份逐字节相同"
    );
    let names: Vec<String> = std::fs::read_dir(&backup_root)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();
    assert!(
        names.iter().any(|name| name.starts_with("before_restore_")),
        "恢复前必须留下副本，实际内容：{names:?}"
    );

    // Recording it must rebuild the snapshot and draft from disk, not patch the
    // old ones: the whole file changed, so any pending edit is meaningless.
    cx.update(|_, cx| {
        view.update(cx, |view, cx| {
            view.state().update(cx, |state, _| {
                let generation = state.reader.generation().0;
                state.record_restore(generation, receipt);
            });
        });
    });

    let (head_after, sha_after, dirty, has_draft, in_flight) = cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        let snapshot = state.snapshot.as_ref().expect("恢复后应仍有快照");
        (
            snapshot.head_id(),
            snapshot.sha256.clone(),
            state.is_dirty(),
            state.draft.is_some(),
            state.save_in_flight,
        )
    });

    assert_eq!(
        head_after,
        Some(0xD346_1392),
        "恢复后快照应反映备份中的头部 ID（valid_head_armor.bin）"
    );
    assert_ne!(sha_after, sha_before, "恢复后 SHA-256 应更新");
    assert!(has_draft, "恢复后应重建草稿");
    assert!(!dirty, "恢复后草稿应为干净状态");
    assert!(!in_flight, "恢复完成后不应仍在写回中");
}

#[gpui_kit::test]
fn stale_restore_receipt_does_not_replace_a_new_document(cx: &mut TestAppContext) {
    let env = ScratchEnv::install();
    let first = env.root().join("first.bin");
    let second = env.root().join("second.bin");
    std::fs::copy(fixture("valid_baseline.bin"), &first).unwrap();
    std::fs::copy(fixture("valid_baseline.bin"), &second).unwrap();

    let (view, mut cx) = build(cx);
    cx.update(|_, cx| {
        view.update(cx, |view, cx| view.open_initial_path(first.clone(), cx));
    });
    cx.run_until_parked();
    let first_generation = cx.update(|_, cx| view.read(cx).state().read(cx).reader.generation().0);

    let backup_root = env.root().join("backups");
    std::fs::create_dir_all(&backup_root).unwrap();
    let backup = backup_root.join("different.sav");
    std::fs::copy(fixture("valid_head_armor.bin"), &backup).unwrap();
    let receipt = local_io::restore_backup(&backup, &first, &backup_root).expect("恢复应成功");

    cx.update(|_, cx| {
        view.update(cx, |view, cx| view.open_initial_path(second.clone(), cx));
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        view.update(cx, |view, cx| {
            view.state().update(cx, |state, _| {
                state.record_restore(first_generation, receipt)
            });
        });
    });

    let (path, head, busy) = cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        let snapshot = state.snapshot.as_ref().expect("第二份存档应保持打开");
        (
            snapshot.path.clone(),
            snapshot.head_id(),
            state.save_in_flight,
        )
    });
    assert_eq!(PathBuf::from(path), second);
    assert_eq!(head, Some(0x0568_48E9));
    assert!(!busy, "旧任务完成后应释放忙碌状态");
}
#[gpui_kit::test]
fn issue_5_favorites_persist_without_equipping(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");
    click(&mut cx, "favorite-row-0");
    click(&mut cx, "favorites-only");
    cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        let items = state.browser_items();
        assert_eq!(items.len(), 1);
        assert!(items[0].favorite);
        assert!(
            AppState::new()
                .catalog
                .get(&items[0].item_key)
                .unwrap()
                .favorite
        );
        assert!(state.head_item_key().is_none());
    });
    click(&mut cx, "favorite-row-0");
    render(&mut cx);
    assert!(cx.debug_bounds("browser-row-0").is_none());
    click(&mut cx, "favorites-only");
    render(&mut cx);
    assert!(cx.debug_bounds("browser-row-0").is_some());
}

#[gpui_kit::test]
fn issue_18_versions_are_scoped_to_ordered_pair(cx: &mut TestAppContext) {
    let env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");
    cx.update(|_, cx| {
        view.read(cx).state().clone().update(cx, |s, cx| {
            s.head_query = "0x1D60FC90".into();
            cx.notify();
        })
    });
    click(&mut cx, "pick-armor:0x1D60FC90");
    let records = ["8.0", "8.1"].map(|version| {
        serde_json::json!({
            "pair":["armor:0x1D60FC90","armor:0xD3461392"], "version":version,
            "date":"2026-12-22", "conditions":"solo", "notes":"", "result":"Uncertain"
        })
    });
    std::fs::write(
        env.root().join("trials.json"),
        serde_json::to_vec(&records).unwrap(),
    )
    .unwrap();
    click(&mut cx, "trial-notes");
    render(&mut cx);
    assert!(cx.debug_bounds("edit-trial-0").is_some() && cx.debug_bounds("edit-trial-1").is_some());
    click(&mut cx, "save-trial");
    click(&mut cx, "swap-armor");
    click(&mut cx, "trial-notes");
    render(&mut cx);
    assert!(cx.debug_bounds("edit-trial-0").is_none() && cx.debug_bounds("edit-trial-1").is_none());
}

#[gpui_kit::test]
fn issue_18_record_is_local_and_editable(cx: &mut TestAppContext) {
    let env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");
    click(&mut cx, "action-copy-body-id-to-head");
    click(&mut cx, "trial-notes");
    click(&mut cx, "trial-result-1");
    click(&mut cx, "save-trial");
    let path = env.root().join("trials.json");
    let records =
        || serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(records()[0]["result"], "Observed");
    click(&mut cx, "trial-notes");
    click(&mut cx, "edit-trial-0");
    click(&mut cx, "trial-result-2");
    click(&mut cx, "save-trial");
    assert_eq!(records()[0]["result"], "NotObserved");
    click(&mut cx, "trial-notes");
    click(&mut cx, "edit-trial-0");
    click(&mut cx, "remove-trial");
    click(&mut cx, "save-trial");
    assert!(records().as_array().unwrap().is_empty());
    cx.update(|_, cx| {
        assert_eq!(
            view.read(cx).state().read(cx).head_item_key().as_deref(),
            Some("armor:0xD3461392")
        )
    });
}

#[gpui_kit::test]
fn issue_17_sharing_only_applies_after_confirmation(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");
    click(&mut cx, "action-copy-body-id-to-head");
    click(&mut cx, "toolbar-presets");
    click(&mut cx, "copy-loadout-code");
    let code = cx.update(|_, cx| cx.read_from_clipboard().unwrap().text().unwrap());
    assert!(code.starts_with("HD2:1:AD3461392:-:"));
    assert_eq!(code.len(), 26);
    click(&mut cx, "action-undo");
    click(&mut cx, "paste-loadout-code");
    cx.update(|_, cx| assert!(!view.read(cx).state().read(cx).is_dirty()));
    click(&mut cx, "apply-loadout-code");
    cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        assert_eq!(state.head_item_key().as_deref(), Some("armor:0xD3461392"));
        assert!(state.body_item_key().is_none());
    });
}

#[gpui_kit::test]
fn review_sharing_two_slots_respects_lock(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");
    let intent = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| {
            view.read(cx)
                .state()
                .read(cx)
                .draft
                .as_ref()
                .unwrap()
                .intent()
                .clone()
        })
    };
    for id in [
        "toolbar-presets",
        "recommended",
        "recommend-0",
        "copy-loadout-code",
    ] {
        click(&mut cx, id);
    }
    let expected = intent(&mut cx);
    for id in ["action-undo", "paste-loadout-code", "apply-loadout-code"] {
        click(&mut cx, id);
    }
    assert_eq!(intent(&mut cx), expected);
    for id in [
        "action-undo",
        "action-copy-body-id-to-head",
        "toggle-body-lock",
    ] {
        click(&mut cx, id);
    }
    let locked = intent(&mut cx);
    assert_ne!(locked, expected);
    click(&mut cx, "paste-loadout-code");
    click(&mut cx, "apply-loadout-code");
    assert_eq!(intent(&mut cx), locked);
    cx.update(|_, cx| assert!(view.read(cx).state().read(cx).body_locked()));
}

#[gpui_kit::test]
fn issue_16_local_preview_is_keyed_and_never_equips(cx: &mut TestAppContext) {
    let env = ScratchEnv::install();
    let images = env.root().join("armor_images");
    std::fs::create_dir_all(&images).unwrap();
    std::fs::write(images.join("armor-0xD3461392.png"), b"broken").unwrap();
    std::fs::write(
        images.join("armor-0x1D60FC90.png"),
        include_bytes!("../assets/app-icon.png"),
    )
    .unwrap();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");
    let search = |cx: &mut VisualTestContext, query: &str| {
        cx.update(|_, cx| {
            view.read(cx).state().clone().update(cx, |s, cx| {
                s.head_query = query.into();
                cx.notify();
            })
        })
    };
    search(&mut cx, "0xD3461392");
    click(&mut cx, "thumb-armor:0xD3461392");
    click(&mut cx, "close-preview");
    cx.update(|_, cx| assert!(!view.read(cx).state().read(cx).is_dirty()));
    search(&mut cx, "0x1D60FC90");
    render(&mut cx);
    assert!(cx.debug_bounds("thumb-armor:0xD3461392").is_none());
    click(&mut cx, "thumb-armor:0x1D60FC90");
    click(&mut cx, "close-preview");
    cx.update(|_, cx| assert!(!view.read(cx).state().read(cx).is_dirty()));
    click(&mut cx, "pick-armor:0x1D60FC90");
}

#[gpui_kit::test]
fn issue_15_compare_without_equipping(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");
    click(&mut cx, "card-body");
    cx.update(|_, cx| {
        view.read(cx).state().clone().update(cx, |s, cx| {
            s.body_query = "0x1D60FC90".into();
            cx.notify();
        })
    });
    click(&mut cx, "compare-row-0");
    render(&mut cx);
    assert!(cx.debug_bounds("delta--100-100-75").is_some());
    click(&mut cx, "close-comparison");
    cx.update(|_, cx| assert!(!view.read(cx).state().read(cx).is_dirty()));
}

#[gpui_kit::test]
fn issue_14_shows_panel_values_without_save(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    for (query, selector) in [
        ("0x1D60FC90", "stats-50-550-125"),
        ("0xD3461392", "stats-150-450-50"),
        ("0xB513FD54", "stats-100-500-100"),
        ("B-16", "stats-unknown"),
        ("0x4F7FB2BD", "stats-unknown"),
        ("0x6351A9AA", "stats-unknown"),
        ("0x6D30F386", "stats-unknown"),
    ] {
        cx.update(|_, cx| {
            view.read(cx).state().clone().update(cx, |s, cx| {
                s.head_query = query.into();
                cx.notify();
            })
        });
        render(&mut cx);
        assert!(cx.debug_bounds(selector).is_some(), "{query}");
    }
}

#[gpui_kit::test]
fn issue_13_weight_filter_combines_with_search(cx: &mut TestAppContext) {
    use loadout_domain::WeightClass::*;
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    cx.update(|_, cx| {
        view.read(cx).state().clone().update(cx, |s, cx| {
            s.head_query = "防爆".into();
            cx.notify();
        })
    });
    for (button, weight) in [
        ("weight-light", Light),
        ("weight-medium", Medium),
        ("weight-heavy", Heavy),
    ] {
        click(&mut cx, button);
        cx.update(|_, cx| {
            let state = view.read(cx).state().read(cx);
            let items = state.browser_items();
            assert!(!items.is_empty());
            assert!(items.iter().all(|i| i.metadata.weight_class == Some(weight)
                && i.metadata
                    .passive_description
                    .as_deref()
                    .unwrap()
                    .contains("爆炸伤害抗性")));
        });
    }
    click(&mut cx, "weight-all");
    cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        assert!(state
            .browser_items()
            .iter()
            .any(|i| i.metadata.weight_class == Some(Light)));
    });
}

#[gpui_kit::test]
fn issue_11_recommendation_previews_and_undoes_both_slots(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");
    click(&mut cx, "toolbar-presets");
    click(&mut cx, "recommended");
    click(&mut cx, "recommend-0");
    cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        assert_eq!(state.head_item_key().as_deref(), Some("armor:0xB513FD54"));
        assert_eq!(state.body_item_key().as_deref(), Some("armor:0x1C6C05FA"));
        assert!(state.presets.presets().is_empty());
    });
    click(&mut cx, "action-undo");
    click(&mut cx, "toggle-body-lock");
    click(&mut cx, "recommend-0");
    cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        assert!(state.head_item_key().is_none() && state.body_item_key().is_none());
    });
}

#[gpui_kit::test]
fn review_ambiguous_head_must_be_selected_explicitly(cx: &mut TestAppContext) {
    use hd2_armor_desk::ui::state::TargetSlot;
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");
    cx.update(|_, cx| {
        view.read(cx).state().clone().update(cx, |s, cx| {
            let id = s.snapshot.as_ref().unwrap().head_id().unwrap();
            for kind in [ItemType::Helmet, ItemType::Armor] {
                s.catalog
                    .insert(Item::new(kind, id, Classification::UserVerified));
            }
            assert!(s.slot_item(TargetSlot::Head).is_none());
            assert!(s.head_label().contains("类型不明确"));
            assert!(s.swapped_intent().is_err());
            cx.notify();
        })
    });
    click(&mut cx, "action-copy-body-id-to-head");
    cx.update(|_, cx| {
        assert!(view
            .read(cx)
            .state()
            .read(cx)
            .head_label()
            .contains("FS-55"))
    });
}

#[test]
fn review_typed_preset_ignores_same_id_helmet() {
    let helmet = Item::new(ItemType::Helmet, 123, Classification::UserVerified);
    let armor = Item::new(ItemType::Armor, 123, Classification::UserVerified);
    let intent = loadout_domain::LoadoutIntent {
        head: loadout_domain::SlotIntent::Set {
            item: AppState::item_ref(&armor),
        },
        ..Default::default()
    };
    let preset = loadout_domain::LoadoutPreset::from_intent("a", "a", &intent, "now");
    let catalog = Catalog::from_items(vec![helmet, armor]).unwrap();
    assert!(loadout_domain::resolve_preset(&preset, &catalog).is_applicable());
}

#[gpui_kit::test]
fn review_normalized_tags_group_search_and_warn_once(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");
    cx.update(|_, cx| {
        view.read(cx).state().clone().update(cx, |s, cx| {
            let mut a = Item::new(ItemType::Armor, 0xD3461392, Classification::UserVerified);
            a.metadata.passive_tags = vec![
                " engineering kit ".into(),
                "ENGINEERING KIT".into(),
                " ".into(),
            ];
            let mut b = Item::new(ItemType::Armor, 123, Classification::UserVerified);
            b.metadata.passive_tags = vec!["Engineering Kit".into()];
            s.catalog = Catalog::from_items(vec![a, b]).unwrap();
            assert_eq!(s.catalog.search("工程包", &Default::default()).len(), 2);
            cx.notify();
        })
    });
    click(&mut cx, "action-copy-body-id-to-head");
    cx.update(|_, cx| {
        assert_eq!(
            view.read(cx).state().read(cx).shared_passives().as_deref(),
            Some("工程包")
        )
    });
    click(&mut cx, "group-passives");
    render(&mut cx);
    assert!(cx.debug_bounds("passive-group-0").is_some());
    assert!(cx.debug_bounds("passive-group-1").is_none());
}

#[test]
fn review_corrupt_presets_are_not_replaced() {
    let env = ScratchEnv::install();
    let ws = Workspace::open(env.root()).unwrap();
    std::fs::write(ws.presets_path(), b"corrupt").unwrap();
    let mut s = AppState::new();
    assert!(s.status.is_error);
    assert!(s.save_presets(Default::default()).is_err());
    assert_eq!(std::fs::read(ws.presets_path()).unwrap(), b"corrupt");
}

#[test]
fn review_reject_unreadable_sizes_before_replacing_presets_and_settings() {
    let _env = ScratchEnv::install();
    let mut s = AppState::new();
    let mut store = s.presets.clone();
    let mut p =
        loadout_domain::LoadoutPreset::from_intent("a", "original", &Default::default(), "now");
    store.upsert(p.clone()).unwrap();
    s.save_presets(store.clone()).unwrap();
    p.name = "甲".repeat(1_400_000);
    store.upsert(p).unwrap();
    assert!(s.save_presets(store).is_err());
    assert_eq!(AppState::new().presets.get("a").unwrap().name, "original");
    assert!(s
        .workspace
        .set_setting("too_big", &"a".repeat(1024 * 1024))
        .is_err());
}

#[test]
fn review_failed_recent_choice_retries_and_preserves_settings() {
    let _env = ScratchEnv::install();
    let mut s = AppState::new();
    let path = s.workspace.settings_path();
    let key = "armor:0xD3461392";
    std::fs::write(&path, b"bad json").unwrap();
    s.record_choice(key.into());
    assert_eq!(std::fs::read(&path).unwrap(), b"bad json");
    s.recent_only = true;
    assert!(s.browser_items().is_empty());
    std::fs::write(&path, br#"{"keep":"yes"}"#).unwrap();
    s.record_choice(key.into());
    assert_eq!(s.workspace.setting("keep").as_deref(), Some("yes"));
    assert_eq!(s.workspace.setting("recent_items").as_deref(), Some(key));
}

#[gpui_kit::test]
fn issue_10_manage_presets_without_changing_draft(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");
    click(&mut cx, "action-copy-body-id-to-head");
    cx.update(|_, cx| {
        view.read(cx).state().clone().update(cx, |state, cx| {
            for id in ["one", "two"] {
                let preset = hd2_armor_desk::ui::state::preset_from_draft(state, id, id).unwrap();
                state.presets.upsert(preset).unwrap();
            }
            cx.notify();
        })
    });
    click(&mut cx, "toolbar-presets");
    click(&mut cx, "manage-two");
    click(&mut cx, "pin-two");
    assert_eq!(AppState::new().presets.presets()[0].preset_id, "two");
    click(&mut cx, "manage-two");
    click(&mut cx, "rename-two");
    click(&mut cx, "rename-input");
    cx.simulate_keystrokes("ctrl-a n e w");
    click(&mut cx, "confirm-preset-edit");
    assert_eq!(AppState::new().presets.get("two").unwrap().name, "new");
    for id in [
        "recommended",
        "recommend-0",
        "recommended",
        "manage-two",
        "overwrite-two",
        "confirm-preset-edit",
    ] {
        click(&mut cx, id);
    }
    assert_eq!(
        AppState::new().presets.get("two").unwrap().body.target_id(),
        Some(0x1C6C05FA)
    );
    click(&mut cx, "manage-two");
    click(&mut cx, "delete-two");
    cx.update(|window, cx| window.close_dialog(cx));
    cx.run_until_parked();
    assert_eq!(AppState::new().presets.get("two").unwrap().name, "new");
    click(&mut cx, "manage-two");
    click(&mut cx, "delete-two");
    assert!(AppState::new().presets.get("two").is_some());
    click(&mut cx, "confirm-preset-edit");
    assert!(AppState::new().presets.get("two").is_none());
    cx.update(|_, cx| assert!(view.read(cx).state().read(cx).head_item_key().is_some()));
}

#[gpui_kit::test]
fn issue_9_recent_choices_are_unique_and_survive_restart(app: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(app);
    open(&view, &mut cx, "valid_baseline.bin");
    let a = "armor:0x01C2A674";
    let b = "armor:0xD3461392";
    for key in [a, b, a] {
        cx.update(|_, cx| {
            view.read(cx).state().clone().update(cx, |state, cx| {
                state.head_query = key[6..].into();
                cx.notify();
            })
        });
        click(
            &mut cx,
            if key == a {
                "pick-armor:0x01C2A674"
            } else {
                "pick-armor:0xD3461392"
            },
        );
    }
    let (reopened, mut ui) = build(app);
    click(&mut ui, "recent-only");
    ui.update(|_, cx| {
        let state = reopened.read(cx).state().read(cx);
        let keys: Vec<_> = state
            .browser_items()
            .iter()
            .map(|item| item.item_key.as_str())
            .collect();
        assert_eq!(keys, [a, b]);
    });
}

#[gpui_kit::test]
fn issue_8_expand_filtered_group_and_select_model(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");
    cx.update(|_, cx| {
        view.read(cx).state().clone().update(cx, |state, cx| {
            state.head_query = "0x01C2A674".into();
            cx.notify();
        });
    });
    click(&mut cx, "group-passives");
    render(&mut cx);
    assert!(cx.debug_bounds("pick-armor:0x01C2A674").is_none());
    assert!(cx.debug_bounds("passive-group-1").is_none());
    click(&mut cx, "passive-group-0");
    click(&mut cx, "pick-armor:0x01C2A674");
    click(&mut cx, "group-passives");
    cx.update(|_, cx| {
        assert_eq!(
            view.read(cx).state().read(cx).head_item_key().as_deref(),
            Some("armor:0x01C2A674")
        )
    });
}

#[gpui_kit::test]
fn browser_renders_armor_passive_details(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);

    cx.update(|_, cx| {
        view.update(cx, |view, cx| {
            view.state().update(cx, |state, cx| {
                state.head_query = "FS-55 蹂躏者（身体护甲）".to_string();
                state.type_filter = Some(ItemType::Armor);
                cx.notify();
            });
        });
    });
    cx.simulate_resize(size(px(1280.0), px(1800.0)));
    render(&mut cx);

    assert!(
        cx.debug_bounds("passive-name-armor:0xD3461392").is_some(),
        "装备库条目应显示被动名称"
    );
    assert!(
        cx.debug_bounds("passive-description-armor:0xD3461392")
            .is_some(),
        "装备库条目应显示被动效果"
    );
}

#[gpui_kit::test]
fn scrolling_catalog_keeps_slot_and_save_controls_visible(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (_, mut cx) = build(cx);
    cx.simulate_resize(size(px(1200.0), px(680.0)));
    render(&mut cx);
    let first_before = cx.debug_bounds("browser-row-0").unwrap();
    let head_before = cx.debug_bounds("card-head").unwrap();
    let save_before = cx.debug_bounds("action-commit").unwrap();
    let list = cx.debug_bounds("armor-browser-list").unwrap();
    assert!(list.size.height > px(100.0), "默认窗口中必须能直接浏览装备");
    assert_eq!(
        first_before.size.width, list.size.width,
        "装备行应填满列表宽度"
    );
    assert!(list.origin.y + list.size.height <= save_before.origin.y);
    let center = point(
        list.origin.x + list.size.width / 2.0,
        list.origin.y + list.size.height / 2.0,
    );
    scroll_wheel(&mut cx, center, -20.0);
    render(&mut cx);
    let first_after = cx.debug_bounds("browser-row-0").unwrap();
    assert!(
        first_after.origin.y < first_before.origin.y,
        "滚轮应移动列表中的装备"
    );
    assert_eq!(cx.debug_bounds("card-head").unwrap(), head_before);
    assert_eq!(cx.debug_bounds("action-commit").unwrap(), save_before);
}

#[gpui_kit::test]
fn catalog_items_after_300_remain_selectable_and_search_resets_the_viewport(
    cx: &mut TestAppContext,
) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");
    cx.update(|_, cx| {
        let state = view.read(cx).state().clone();
        state.update(cx, |state, cx| {
            state.catalog = Catalog::from_items(
                (0..400)
                    .map(|index| {
                        let mut item = Item::new(
                            ItemType::Armor,
                            0x1000_0000 + index,
                            Classification::UserVerified,
                        );
                        item.display_name = format!("护甲 {index:04}");
                        item
                    })
                    .collect(),
            )
            .unwrap();
            cx.notify();
        });
    });
    cx.simulate_resize(size(px(1200.0), px(680.0)));
    render(&mut cx);
    let list = cx.debug_bounds("armor-browser-list").unwrap();
    let center = point(
        list.origin.x + list.size.width / 2.0,
        list.origin.y + list.size.height / 2.0,
    );
    scroll_wheel(&mut cx, center, -100_000.0);
    render(&mut cx);
    click(&mut cx, "pick-armor:0x1000018F");
    assert_eq!(
        cx.update(|_, cx| view.read(cx).state().read(cx).head_item_key()),
        Some("armor:0x1000018F".into()),
        "目录末尾的装备也必须可选，不能因渲染上限丢失"
    );
    cx.update(|_, cx| {
        let state = view.read(cx).state().clone();
        state.update(cx, |state, cx| {
            state.head_query = "护甲 0000".into();
            cx.notify();
        });
    });
    click(&mut cx, "pick-armor:0x10000000");
    assert_eq!(
        cx.update(|_, cx| view.read(cx).state().read(cx).head_item_key()),
        Some("armor:0x10000000".into()),
        "筛选后应回到新结果，而不是留在旧列表底部"
    );
}

#[gpui_kit::test]
fn first_run_seeds_the_bundled_v2_catalog(cx: &mut TestAppContext) {
    let env = ScratchEnv::install();
    cx.update(gpui_kit::init);
    let state = cx.new(|_| AppState::new());

    let (
        items,
        armors,
        verified_armors,
        enriched_armors,
        fs55_passive,
        demo_trooper_name,
        trident_type,
        catalog_path,
    ) = cx.update(|cx| {
        let state = state.read(cx);
        (
            state.catalog.len(),
            state
                .catalog
                .items()
                .iter()
                .filter(|item| item.item_type == ItemType::Armor)
                .count(),
            state
                .catalog
                .items()
                .iter()
                .filter(|item| {
                    item.item_type == ItemType::Armor
                        && item.classification == Classification::UserVerified
                })
                .count(),
            state
                .catalog
                .items()
                .iter()
                .filter(|item| {
                    item.item_type == ItemType::Armor
                        && !item.display_name.trim().is_empty()
                        && !item.metadata.passive_tags.is_empty()
                        && item
                            .metadata
                            .passive_description
                            .as_deref()
                            .is_some_and(|description| !description.trim().is_empty())
                })
                .count(),
            state
                .catalog
                .items()
                .iter()
                .find(|item| item.display_name == "FS-55 蹂躏者（身体护甲）")
                .map(|item| {
                    (
                        item.metadata.passive_tags.clone(),
                        item.metadata.passive_description.clone(),
                    )
                }),
            state
                .catalog
                .items()
                .iter()
                .find(|item| item.id_u32 == 0xA453_85CD)
                .map(|item| item.display_name.clone()),
            state
                .catalog
                .items()
                .iter()
                .find(|item| item.display_name == "LAS-13 三叉戟")
                .map(|item| item.item_type),
            state.workspace.catalog_path(),
        )
    });
    assert_eq!(items, 157, "应完整加载内置目录");
    assert_eq!(armors, 132, "内置目录应包含全部身体护甲");
    assert_eq!(verified_armors, 132, "内置身体护甲应可直接选择");
    assert_eq!(
        enriched_armors, 132,
        "每件有名称的已识别身体护甲都应附带被动名称和效果"
    );
    assert_eq!(
        fs55_passive,
        Some((
            vec!["Fortified".to_string()],
            Some("蹲下或趴下时后坐力进一步降低 30%；爆炸伤害抗性提高 50%。".to_string()),
        )),
        "已知护甲应携带可直接展示的被动详情"
    );
    assert_eq!(
        demo_trooper_name.as_deref(),
        Some("TG-122 爆破兵"),
        "爆破兵型号应使用资料源中的 TG-122"
    );
    assert_eq!(
        trident_type,
        Some(ItemType::PrimaryWeapon),
        "LAS-13 三叉戟应归类为主要武器而不是身体护甲"
    );
    assert_eq!(catalog_path, env.root().join("catalog.v2.json"));
    let persisted = std::fs::read_to_string(catalog_path).expect("首次启动应落盘内置目录");
    let catalog = Catalog::from_document_json(&persisted).unwrap();
    assert_eq!(catalog.len(), 157);
    let tags: std::collections::HashSet<_> = catalog
        .items()
        .iter()
        .flat_map(|item| &item.metadata.passive_tags)
        .collect();
    assert_eq!(tags.len(), 34);
    for (id, name) in [
        (0x6C1E_0EEC, "PS-01 星际士兵"),
        (0x60B4_236E, "PS-26 死亡突击队"),
    ] {
        let armor = catalog.get_typed(id, ItemType::Armor).unwrap();
        assert_eq!(armor.display_name, name);
        assert_eq!(armor.metadata.passive_tags, ["Personal Shield"]);
        assert!(armor.observations.is_empty());
    }
}

#[gpui_kit::test]
fn legacy_bundle_upgrades_once_without_losing_edits(cx: &mut TestAppContext) {
    let env = ScratchEnv::install();
    let workspace = Workspace::open(env.root()).unwrap();
    let bundle = Catalog::from_document_json(include_str!("../assets/catalog.v2.json")).unwrap();
    let mut old: Vec<_> = bundle
        .items()
        .iter()
        .filter(|i| i.item_type != ItemType::Armor || !i.observations.is_empty())
        .cloned()
        .collect();
    assert_eq!(old.len(), 93);
    for item in &mut old {
        match item.id_u32 {
            0xDE63_1A28 => {
                item.display_name = "O-2 重装操作者".into();
                item.metadata = bundle.get("armor:0x2E706DB8").unwrap().metadata.clone();
            }
            0x2E70_6DB8 => {
                item.display_name.clear();
                item.metadata = Default::default();
            }
            0xB69D_F10D | 0xC7A5_782F => {
                item.metadata.passive_tags = vec!["Supplementary Adrenaline".into()];
                item.display_name = "自定义名称".into();
                item.note = "我的备注".into();
                item.favorite = true;
            }
            _ => {}
        }
    }
    workspace
        .save_catalog(&Catalog::from_items(old).unwrap())
        .unwrap();
    cx.update(gpui_kit::init);
    let _first = cx.new(|_| AppState::new());
    let upgraded = workspace.load_catalog().unwrap();
    assert_eq!(upgraded.len(), 157);
    for key in [
        "armor:0xDE631A28",
        "armor:0x2E706DB8",
        "armor:0x6C1E0EEC",
        "armor:0x60B4236E",
    ] {
        assert_eq!(upgraded.get(key), bundle.get(key));
    }
    for key in ["armor:0xB69DF10D", "armor:0xC7A5782F"] {
        let item = upgraded.get(key).unwrap();
        assert_eq!(item.metadata.passive_tags, ["Supplemental Adrenaline"]);
        assert_eq!(item.display_name, "自定义名称");
        assert_eq!(item.note, "我的备注");
        assert!(item.favorite);
    }
    let before = std::fs::read(workspace.catalog_path()).unwrap();
    let _second = cx.new(|_| AppState::new());
    assert_eq!(before, std::fs::read(workspace.catalog_path()).unwrap());
}

#[gpui_kit::test]
fn existing_portable_catalog_takes_precedence_over_the_bundle(cx: &mut TestAppContext) {
    let env = ScratchEnv::install();
    let workspace = Workspace::open(env.root()).unwrap();
    let mut item = Item::new(ItemType::Armor, 0xAABB_CCDD, Classification::UserVerified);
    item.display_name = "玩家自定义护甲".to_string();
    workspace
        .save_catalog(&Catalog::from_items(vec![item]).unwrap())
        .unwrap();

    cx.update(gpui_kit::init);
    let state = cx.new(|_| AppState::new());
    cx.update(|cx| {
        let catalog = &state.read(cx).catalog;
        assert_eq!(catalog.len(), 1, "已有目录不能与内置目录强制合并");
        assert!(catalog.get("armor:0xAABBCCDD").is_some());
    });
}

#[gpui_kit::test]
fn new_layout_opens_with_equipment_and_write_capability(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_new_baseline.bin");
    render(&mut cx);
    cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        assert!(state.can_write());
        let snapshot = state.snapshot.as_ref().unwrap();
        assert_eq!(snapshot.head_id(), Some(0x9F73_133E));
        assert_eq!(snapshot.body_id(), Some(0x5D0D_8002));
        assert_eq!(snapshot.payload.len(), 572_092);
        assert!(snapshot.readonly_reason.is_none());
    });
}

#[gpui_kit::test]
fn bundled_secondary_type_migrates_unknown_without_losing_user_data(cx: &mut TestAppContext) {
    let env = ScratchEnv::install();
    let workspace = Workspace::open(env.root()).unwrap();
    let mut item = Item::new(ItemType::Unknown, 0x335B_8A1A, Classification::Unknown);
    item.display_name = "我的最后通牒".into();
    item.note = "保留我的备注".into();
    item.aliases = vec!["自定义别名".into()];
    item.favorite = true;
    item.observations.push(loadout_domain::Observation {
        observed_offset: 0x15,
        observed_slot: loadout_domain::SlotObservation::Unknown,
        first_seen: None,
        last_seen: None,
        count: Some(7),
        source_digest: None,
        source_format: loadout_domain::SourceFormat::LegacyJson,
    });
    workspace
        .save_catalog(&Catalog::from_items(vec![item.clone()]).unwrap())
        .unwrap();
    cx.update(gpui_kit::init);
    let _state = cx.new(|_| AppState::new());
    item.item_key = Item::make_key(ItemType::SecondaryWeapon, item.id_u32);
    item.item_type = ItemType::SecondaryWeapon;
    item.classification = Classification::UserVerified;
    let persisted = workspace.load_catalog().unwrap();
    assert_eq!(persisted.items(), &[item.clone()]);
    assert!(persisted.get("unknown:0x335B8A1A").is_none());
    let _reopened = cx.new(|_| AppState::new());
    assert_eq!(workspace.load_catalog().unwrap().items(), &[item]);
}

#[gpui_kit::test]
fn bundled_type_migration_preserves_explicit_choices_and_collisions(cx: &mut TestAppContext) {
    let env = ScratchEnv::install();
    let workspace = Workspace::open(env.root()).unwrap();
    cx.update(gpui_kit::init);
    let explicit = Item::new(ItemType::Unknown, 0x335B_8A1A, Classification::UserVerified);
    workspace
        .save_catalog(&Catalog::from_items(vec![explicit.clone()]).unwrap())
        .unwrap();
    let _state = cx.new(|_| AppState::new());
    assert_eq!(workspace.load_catalog().unwrap().items(), &[explicit]);
    let unknown = Item::new(ItemType::Unknown, 0x335B_8A1A, Classification::Unknown);
    let typed = Item::new(
        ItemType::SecondaryWeapon,
        0x335B_8A1A,
        Classification::UserVerified,
    );
    let entries = vec![unknown, typed];
    workspace
        .save_catalog(&Catalog::from_items(entries.clone()).unwrap())
        .unwrap();
    let _reopened = cx.new(|_| AppState::new());
    assert_eq!(
        workspace.load_catalog().unwrap().items(),
        entries.as_slice()
    );
}

#[gpui_kit::test]
fn existing_seeded_catalog_promotes_collected_armors_to_user_verified(cx: &mut TestAppContext) {
    let env = ScratchEnv::install();
    let workspace = Workspace::open(env.root()).unwrap();
    let mut item = Item::new(
        ItemType::Armor,
        0x01C2_A674,
        Classification::InferredFromBodyObservation,
    );
    item.display_name = "AD-26 血刃科技".to_string();
    workspace
        .save_catalog(&Catalog::from_items(vec![item]).unwrap())
        .unwrap();

    cx.update(gpui_kit::init);
    let state = cx.new(|_| AppState::new());
    cx.update(|cx| {
        let item = state
            .read(cx)
            .catalog
            .get("armor:0x01C2A674")
            .expect("采集目录条目应保留");
        assert_eq!(item.classification, Classification::UserVerified);
        assert_eq!(
            item.metadata.passive_tags,
            ["Adreno-Defibrillator"],
            "旧版便携目录应补齐内置被动名称"
        );
        assert!(
            item.metadata
                .passive_description
                .as_deref()
                .is_some_and(|description| description.contains("短暂复苏")),
            "旧版便携目录应补齐内置被动效果"
        );
    });

    let persisted = workspace.load_catalog().unwrap();
    let item = persisted
        .get("armor:0x01C2A674")
        .expect("升级后的目录应保存");
    assert_eq!(item.classification, Classification::UserVerified);
    assert_eq!(
        item.metadata.passive_tags,
        ["Adreno-Defibrillator"],
        "补齐的被动元数据应写回便携目录"
    );
}

#[gpui_kit::test]
fn first_run_requires_explicit_legal_acknowledgement(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    LEGAL_ACKNOWLEDGED.store(false, std::sync::atomic::Ordering::SeqCst);
    let (view, mut cx) = build_with_legal_state(cx, false);

    let initial_path = fixture("valid_baseline.bin");
    cx.update(|_, cx| {
        view.update(cx, |view, cx| view.open_initial_path(initial_path, cx));
    });
    cx.run_until_parked();
    assert!(
        cx.update(|_, cx| view.read(cx).state().read(cx).snapshot.is_none()),
        "确认前不能读取命令行传入的存档"
    );

    render(&mut cx);
    assert!(
        cx.debug_bounds("dialog-layer").is_some(),
        "首次启动应显示模态层"
    );
    assert!(
        cx.debug_bounds("legal-risk-acknowledge").is_some(),
        "模态窗口应提供唯一的明确确认按钮"
    );

    cx.update(|window, cx| window.press("escape", cx));
    cx.run_until_parked();
    render(&mut cx);
    assert!(
        cx.debug_bounds("legal-risk-acknowledge").is_some(),
        "Escape 不得绕过强制确认"
    );

    click(&mut cx, "legal-risk-acknowledge");
    assert!(
        LEGAL_ACKNOWLEDGED.load(std::sync::atomic::Ordering::SeqCst),
        "点击确认必须持久化确认记录"
    );
    render(&mut cx);
    assert!(
        cx.debug_bounds("dialog-layer").is_none(),
        "成功记录确认后应关闭模态窗口"
    );
    assert!(
        cx.update(|_, cx| view.read(cx).state().read(cx).snapshot.is_some()),
        "确认后才应读取排队的初始存档"
    );
}

#[gpui_kit::test]
fn update_failures_offer_a_releases_page_fallback(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);

    click(&mut cx, "toolbar-tools");
    render(&mut cx);
    assert!(
        cx.debug_bounds("toolbar-update").is_some(),
        "工具栏应提供更新检查入口"
    );

    cx.update(|_, cx| {
        let state = view.read(cx).state().clone();
        state.update(cx, |state, cx| {
            state.update_state =
                hd2_armor_desk::update::UpdateState::CheckFailed("网络不可用".to_string());
            cx.notify();
        });
    });
    render(&mut cx);
    assert!(
        cx.debug_bounds("update-open-releases").is_some(),
        "检查失败时应提供 Releases 页面按钮"
    );

    cx.update(|_, cx| {
        let state = view.read(cx).state().clone();
        state.update(cx, |state, cx| {
            state.update_state =
                hd2_armor_desk::update::UpdateState::DownloadFailed("磁盘已满".to_string());
            cx.notify();
        });
    });
    render(&mut cx);
    assert!(
        cx.debug_bounds("update-open-releases").is_some(),
        "下载失败时仍应提供 Releases 页面按钮"
    );

    cx.update(|_, cx| {
        let state = view.read(cx).state().clone();
        state.update(cx, |state, cx| {
            state.update_state =
                hd2_armor_desk::update::UpdateState::InstallFailed("权限不足".to_string());
            cx.notify();
        });
    });
    render(&mut cx);
    assert!(
        cx.debug_bounds("update-open-releases").is_some(),
        "安装失败时应提供 Releases 页面按钮"
    );
}

#[gpui_kit::test]
fn update_download_banner_shows_live_progress(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    let release = hd2_armor_desk::update::ReleaseInfo {
        tag: "release-20260921-120000000-UTC8".to_string(),
        name: "HD2 Armor Desk 20260921-120000000-UTC8".to_string(),
        page_url: hd2_armor_desk::update::RELEASES_PAGE_URL.to_string(),
        package: hd2_armor_desk::update::ReleasePackage {
            name: "package.zip".to_string(),
            download_url: "https://github.com/lona-cn/hd2-sav-editor/releases/download/package.zip"
                .to_string(),
            size: 100,
            digest: Some(format!("sha256:{}", "a".repeat(64))),
        },
    };
    cx.update(|_, cx| {
        view.update(cx, |view, cx| {
            view.state().update(cx, |state, cx| {
                state.update_state = hd2_armor_desk::update::UpdateState::Downloading(release, 37);
                cx.notify();
            });
        });
    });
    render(&mut cx);

    let track = cx
        .debug_bounds("update-download-progress")
        .expect("下载进度条轨道应渲染");
    let fill = cx
        .debug_bounds("update-download-progress-fill")
        .expect("下载进度条填充应渲染");
    assert!(
        fill.size.width > px(0.0) && fill.size.width < track.size.width,
        "37% 的进度应显示为非空且未满的填充"
    );
    assert!(
        cx.debug_bounds("update-download-percent").is_some(),
        "进度条应显示精确百分比"
    );
}

#[gpui_kit::test]
fn update_install_waits_for_unsaved_draft_to_be_resolved(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");

    cx.update(|_, cx| {
        view.update(cx, |view, cx| {
            view.state().update(cx, |state, cx| {
                state.head_query = "0x01C2A674".to_string();
                cx.notify();
            });
        });
    });
    cx.simulate_resize(size(px(1280.0), px(1800.0)));
    click(&mut cx, "pick-armor:0x01C2A674");

    let release = hd2_armor_desk::update::ReleaseInfo {
        tag: "release-20260921-120000000-UTC8".to_string(),
        name: "HD2 Armor Desk 20260921-120000000-UTC8".to_string(),
        page_url: hd2_armor_desk::update::RELEASES_PAGE_URL.to_string(),
        package: hd2_armor_desk::update::ReleasePackage {
            name: "package.zip".to_string(),
            download_url: "https://github.com/lona-cn/hd2-sav-editor/releases/download/package.zip"
                .to_string(),
            size: 1,
            digest: Some(format!("sha256:{}", "a".repeat(64))),
        },
    };
    let receipt = hd2_armor_desk::update::DownloadReceipt {
        path: PathBuf::from("staged/package.zip"),
        transaction_dir: PathBuf::from("staged"),
        bytes: 1,
        sha256: "a".repeat(64),
    };
    cx.update(|_, cx| {
        view.update(cx, |view, cx| {
            view.state().update(cx, |state, cx| {
                state.update_state =
                    hd2_armor_desk::update::UpdateState::Downloaded(release, receipt);
                state.status = hd2_armor_desk::ui::state::StatusLine::info("downloaded");
                cx.notify();
            });
        });
    });
    render(&mut cx);
    assert!(
        cx.debug_bounds("update-install").is_some(),
        "已下载更新应显示安装按钮"
    );
    click(&mut cx, "update-install");

    let (update_state, status) = cx.update(|_, cx| {
        let state = view.read(cx).state().read(cx);
        (state.update_state.clone(), state.status.clone())
    });
    assert!(
        matches!(
            update_state,
            hd2_armor_desk::update::UpdateState::Downloaded(_, _)
        ),
        "有未保存草稿时不应启动安装"
    );
    assert_eq!(
        status.text, "downloaded",
        "未保存草稿时安装按钮应禁用，而不是只在启动后拒绝"
    );
}

#[gpui_kit::test]
fn app_state_defaults_are_safe(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    cx.update(gpui_kit::init);
    let state = cx.new(|_| AppState::new());

    let (watching, in_flight, has_snapshot, has_draft, diagnostics) = cx.update(|cx| {
        let state = state.read(cx);
        (
            state.watching,
            state.save_in_flight,
            state.snapshot.is_some(),
            state.draft.is_some(),
            state.show_diagnostics,
        )
    });

    assert!(!watching, "默认不监视");
    assert!(!in_flight, "默认没有写回任务");
    assert!(!has_snapshot, "默认没有打开存档");
    assert!(!has_draft, "默认没有草稿");
    assert!(!diagnostics, "诊断默认收起");

    // Keep the imports used by the click helper honest about their types.
    let _ = MouseButton::Left;
    let _ = px(0.0);
}

#[gpui_kit::test]
fn qq_group_click_copies_only_digits_and_confirms_for_three_seconds(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (_view, mut cx) = build(cx);
    render(&mut cx);
    let icon = cx.debug_bounds("copy-qq-group").unwrap();
    assert!(icon.size.width <= px(28.));
    cx.simulate_mouse_move(icon.center(), None, Modifiers::default());
    cx.run_until_parked();
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    render(&mut cx);
    assert!(cx.debug_bounds("qq-invite").is_some());
    click(&mut cx, "copy-qq-group");
    assert_eq!(
        cx.read_from_clipboard().unwrap().text().unwrap(),
        "364057904"
    );
    render(&mut cx);
    assert!(cx.debug_bounds("qq-copied").is_some());
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(2999));
    render(&mut cx);
    assert!(cx.debug_bounds("qq-copied").is_some());
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(1));
    render(&mut cx);
    assert!(cx.debug_bounds("qq-copied").is_none());
}

#[gpui_kit::test]
fn secondary_views_return_to_a_usable_catalog_at_minimum_size(cx: &mut TestAppContext) {
    let _env = ScratchEnv::install();
    let (view, mut cx) = build(cx);
    open(&view, &mut cx, "valid_baseline.bin");
    cx.update(|_, cx| {
        let state = view.read(cx).state().clone();
        state.update(cx, |state, cx| {
            state.head_query = "0x01C2A674".into();
            cx.notify();
        });
    });
    cx.simulate_resize(size(px(960.0), px(640.0)));
    click(&mut cx, "toolbar-presets");
    click(&mut cx, "toolbar-tools");
    click(&mut cx, "toolbar-diagnostics");
    click(&mut cx, "close-file-info");
    render(&mut cx);
    let list = cx.debug_bounds("armor-browser-list").unwrap();
    let pick = cx.debug_bounds("pick-armor:0x01C2A674").unwrap();
    assert!(pick.origin.y >= list.origin.y);
    assert!(pick.origin.y + pick.size.height <= list.origin.y + list.size.height);
    click(&mut cx, "pick-armor:0x01C2A674");
    assert_eq!(
        cx.update(|_, cx| view.read(cx).state().read(cx).head_item_key()),
        Some("armor:0x01C2A674".into()),
        "查看预设和文件信息后，最小窗口中仍应能选择装备"
    );
}
