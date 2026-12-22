//! Application state: what the window shows, and the only place that talks to
//! `local_io`.
//!
//! Threading rules followed here:
//! * the UI thread owns `AppState`; every mutation happens inside `update`;
//! * file reads, imports, hashing and encoding run on the background executor
//!   and return plain data;
//! * results carry the generation they were produced for, and a stale result is
//!   dropped instead of being applied to the wrong document.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

use crate::update::{UpdateState, CURRENT_RELEASE_TAG};
use gpui_kit::{AppContext as _, AsyncApp, Context, Task, WeakEntity};
use loadout_domain::{
    apply_catalog_delta, import_legacy_csv, import_legacy_json, import_v2_json, preview_intent,
    resolve_import, Catalog, Classification, Draft, HumanReadableDiff, ItemRef, ItemType,
    LoadoutPreset, PresetStore, SlotIntent, Snapshot, TypeResolution, MAX_IMPORT_BYTES,
};
use local_io::{
    commit_to_source, commit_to_source_force_latest, prepare_commit, read_bounded, restore_backup,
    save_copy, sha256_hex, BackupEntry, CommitReceipt, CopyReceipt, MonitorEvent, PreparedCommit,
    SaveCandidate, StableReader, Workspace,
};
use sav_codec::{LengthMismatch, SaveImage, MAX_INPUT};

const BUNDLED_CATALOG_JSON: &str = include_str!("../../assets/catalog.v2.json");

fn sync_bundled_catalog_facts(catalog: &mut Catalog, bundled: &Catalog) -> (usize, usize, usize) {
    // The original 68 armors have save observations; SDK-only additions do not.
    // Recognize the old bundle by IDs, not editable names, and leave custom subsets alone.
    let upgrade_bundle = bundled
        .items()
        .iter()
        .filter(|item| item.item_type == ItemType::Armor && !item.observations.is_empty())
        .all(|item| !catalog.by_id(item.id_u32).is_empty());
    let mut added = 0;
    let verified = bundled
        .items()
        .iter()
        .filter(|item| item.classification == Classification::UserVerified);
    let mut promoted = 0;
    let mut enriched = 0;
    for source in verified {
        // Only migrate an unclassified unknown entry when no typed entry exists.
        // Never replace an explicit user classification or merge colliding keys.
        let candidate = catalog.get(&source.item_key).or_else(|| {
            if catalog
                .items()
                .iter()
                .any(|item| item.id_u32 == source.id_u32 && item.item_type != ItemType::Unknown)
            {
                return None;
            }
            catalog
                .get_typed(source.id_u32, ItemType::Unknown)
                .filter(|item| !item.classification.is_authoritative())
        });
        let Some(candidate) = candidate else {
            if upgrade_bundle
                && source.item_type == ItemType::Armor
                && catalog.by_id(source.id_u32).is_empty()
                && catalog.len() < loadout_domain::catalog::MAX_ITEMS
            {
                catalog.insert(source.clone());
                added += 1;
            }
            continue;
        };
        let item_key = candidate.item_key.clone();
        let needs_promotion = !candidate.classification.is_authoritative();
        let resolved_key = if needs_promotion {
            match catalog.confirm_type(&item_key, source.item_type) {
                Ok(resolved_key) => {
                    promoted += 1;
                    resolved_key
                }
                Err(_) => item_key,
            }
        } else {
            item_key
        };
        let Some(existing) = catalog.get(&resolved_key) else {
            continue;
        };
        if existing.item_type != ItemType::Armor {
            continue;
        }
        let mut item = existing.clone();
        // Only replace exact shipped defaults, independently of custom names/notes.
        if item.id_u32 == 0xDE63_1A28 {
            if item.display_name == "O-2 重装操作者" {
                item.display_name.clear();
            }
            if item.metadata.passive_tags == ["Oxygenator"] {
                item.metadata.passive_tags.clear();
            }
            if item.metadata.passive_description.as_deref()
                == Some("提高步行与奔跑速度；提高滑铲速度并延长滑铲时间。")
            {
                item.metadata.passive_description = None;
            }
        }
        if matches!(item.id_u32, 0xB69D_F10D | 0xC7A5_782F)
            && item.metadata.passive_tags == ["Supplementary Adrenaline"]
        {
            item.metadata.passive_tags.clear();
        }
        if item.display_name.trim().is_empty() {
            item.display_name.clone_from(&source.display_name);
        }
        for alias in &source.aliases {
            if item.aliases.len() < 64 && !item.aliases.contains(alias) {
                item.aliases.push(alias.clone());
            }
        }
        item.metadata.fill_missing(&source.metadata);
        if item != *existing {
            catalog.insert(item);
            enriched += 1;
        }
    }
    (promoted, enriched, added)
}

/// A loaded import preview plus the decisions made about it.
#[derive(Clone)]
pub struct PendingImport {
    pub preview: loadout_domain::ImportPreview,
    /// Manual type overrides for ambiguous records, keyed by ID.
    pub resolutions: BTreeMap<u32, TypeResolution>,
    /// Where the untouched copy of the user's source file was archived.
    pub archive_path: Option<PathBuf>,
}

/// Which slot a selection is being made for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetSlot {
    Head,
    Body,
}

/// How a source write handles a draft whose disk baseline has changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitMode {
    /// Require the source to match the draft baseline.
    Safe,
    /// Reapply the requested armor slots to the latest valid source revision.
    ForceLatest,
}

/// Bottom-bar status text and its severity.
#[derive(Debug, Clone, PartialEq)]
pub struct StatusLine {
    pub text: String,
    pub is_error: bool,
}

impl StatusLine {
    pub fn info(text: impl Into<String>) -> StatusLine {
        StatusLine {
            text: text.into(),
            is_error: false,
        }
    }

    pub fn error(text: impl Into<String>) -> StatusLine {
        StatusLine {
            text: text.into(),
            is_error: true,
        }
    }
}

/// A save candidate offered in the open dialog.
#[derive(Debug, Clone, PartialEq)]
pub struct CandidateRow {
    pub path: PathBuf,
    pub description: String,
}

/// Everything the window renders from.
pub struct AppState {
    pub workspace: Workspace,
    pub catalog: Catalog,
    pub presets: PresetStore,
    pub preset_error: Option<String>,
    pub draft: Option<Draft>,
    pub diff: Option<HumanReadableDiff>,
    pub status: StatusLine,
    pub snapshot: Option<Snapshot>,
    pub candidates: Vec<CandidateRow>,
    pub pending_import: Option<PendingImport>,

    /// Search text for the catalog browser.
    pub head_query: String,
    pub body_query: String,
    /// Which slot the browser is choosing for.
    pub target_slot: TargetSlot,
    pub type_filter: Option<ItemType>,
    pub weight_filter: Option<loadout_domain::WeightClass>,
    pub favorites_only: bool,
    pub recent_only: bool,
    recent_keys: Vec<String>,

    /// Monitoring.
    pub reader: StableReader,
    pub watching: bool,
    pub last_disk_revision: Option<String>,
    /// Canonical target of the active read or length diagnosis, not of a retained draft.
    pub(crate) restore_target: Option<PathBuf>,

    /// One save job at a time.
    pub save_in_flight: bool,
    pub last_commit: Option<CommitReceipt>,
    pub last_copy: Option<CopyReceipt>,
    /// Result of the last read-back verification, shown in the diagnostics panel.
    pub last_verify_note: Option<String>,
    /// Diagnostic only: the bytes never became a snapshot or a draft.
    pub length_mismatch: Option<LengthMismatch>,
    pub show_diagnostics: bool,
    /// GitHub Release update check and package download status.
    pub update_state: UpdateState,

    /// Handle for the polling loop; kept so it is not dropped.
    pub watch_task: Option<Task<()>>,
}

impl AppState {
    /// Build the initial state, loading the workspace.
    #[allow(clippy::new_without_default)] // The default workspace depends on the environment.
    pub fn new() -> AppState {
        let workspace_root = Workspace::default_root();
        let workspace = Workspace::open(&workspace_root).unwrap_or_else(|error| {
            panic!(
                "无法在软件目录创建工作区 {}：{error}",
                workspace_root.display()
            )
        });
        let bundled_catalog = Catalog::from_document_json(BUNDLED_CATALOG_JSON)
            .expect("发布包内置的 catalog.v2.json 必须有效");
        let (catalog, catalog_status) = if workspace.catalog_path().is_file() {
            match workspace.load_catalog() {
                Ok(mut catalog) => {
                    let (promoted, enriched, added) =
                        sync_bundled_catalog_facts(&mut catalog, &bundled_catalog);
                    let status = if promoted == 0 && enriched == 0 && added == 0 {
                        None
                    } else {
                        Some(match workspace.save_catalog(&catalog) {
                            Ok(()) => StatusLine::info(format!(
                                "已更新目录：新增 {added} 件护甲，确认 {promoted} 件装备分类，更新 {enriched} 件护甲资料"
                            )),
                            Err(error) => StatusLine::error(format!(
                                "目录已在本次运行中更新，但无法保存：{error}"
                            )),
                        })
                    };
                    (catalog, status)
                }
                Err(error) => (
                    Catalog::default(),
                    Some(StatusLine::error(format!(
                        "已有目录无法读取，未使用内置目录覆盖：{error}"
                    ))),
                ),
            }
        } else {
            let status = match workspace.save_catalog(&bundled_catalog) {
                Ok(()) => StatusLine::info(format!(
                    "已初始化内置目录：{} 件物品",
                    bundled_catalog.len()
                )),
                Err(error) => {
                    StatusLine::error(format!("已加载内置目录，但无法保存到软件目录：{error}"))
                }
            };
            (bundled_catalog, Some(status))
        };
        let (presets, preset_error) = match workspace.load_presets() {
            Ok(store) => (store, None),
            Err(e) => (
                PresetStore::default(),
                Some(format!(
                    "预设读取失败，已暂停保存。请恢复预设文件后重启：{e}"
                )),
            ),
        };
        let status = preset_error
            .clone()
            .map(StatusLine::error)
            .or(catalog_status)
            .unwrap_or_else(|| {
                StatusLine::info(if catalog.is_empty() {
                    "目录为空：可点击“导入目录”选择 catalog.json、v2 JSON 或 CSV".to_string()
                } else {
                    format!("已载入 {} 件物品", catalog.len())
                })
            });

        let recent_keys = workspace
            .setting("recent_items")
            .unwrap_or_default()
            .lines()
            .filter(|key| catalog.get(key).is_some())
            .take(10)
            .map(str::to_owned)
            .collect();
        AppState {
            workspace,
            recent_keys,
            recent_only: false,
            catalog,
            presets,
            preset_error,
            draft: None,
            diff: None,
            status,
            snapshot: None,
            candidates: Vec::new(),
            pending_import: None,
            head_query: String::new(),
            body_query: String::new(),
            target_slot: TargetSlot::Head,
            type_filter: None,
            weight_filter: None,
            favorites_only: false,
            reader: StableReader::default(),
            watching: false,
            last_disk_revision: None,
            restore_target: None,
            save_in_flight: false,
            last_commit: None,
            last_copy: None,
            last_verify_note: None,
            length_mismatch: None,
            show_diagnostics: false,
            update_state: UpdateState::Idle,
            watch_task: None,
        }
    }

    /// Whether a draft exists and differs from its base.
    pub fn is_dirty(&self) -> bool {
        self.draft.as_ref().map(Draft::is_dirty).unwrap_or(false)
    }

    /// Find a catalog entry by ID, preferring the type the user is targeting.
    pub fn item_by_id(&self, id: u32, prefer: Option<ItemType>) -> Option<&loadout_domain::Item> {
        let mut fallback = None;
        for item in self.catalog.items() {
            if item.id_u32 != id {
                continue;
            }
            if Some(item.item_type) == prefer {
                return Some(item);
            }
            if fallback.is_none() {
                fallback = Some(item);
            }
        }
        fallback
    }

    /// Whether a snapshot is loaded and writable.
    pub fn can_write(&self) -> bool {
        self.restore_target.is_some()
            && self.length_mismatch.is_none()
            && self.snapshot.as_ref().is_some_and(|snap| snap.writable)
    }

    /// The shareable report deliberately excludes paths and the rest of the payload.
    pub fn length_diagnostic_lines(&self) -> Option<[String; 6]> {
        let diagnostic = self.length_mismatch.or_else(|| {
            self.snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.compatibility_warning)
        })?;
        let delta = i64::from(diagnostic.logical) - i64::from(diagnostic.stored);
        let header: String = diagnostic
            .header
            .iter()
            .map(|byte| format!("{byte:02X}"))
            .collect();
        let checksum = if diagnostic.checksum_matches_outer_length {
            "匹配"
        } else {
            "不匹配"
        };
        Some([
            format!("HD2 双甲配置器 {CURRENT_RELEASE_TAG} · 存档长度诊断"),
            format!("外层逻辑长度：{} 字节", diagnostic.logical),
            format!("正文头部长度值（0x08）：{}", diagnostic.stored),
            format!("长度差值（外层减正文头部）：{delta:+} 字节"),
            format!("解压正文前 12 字节：{header}"),
            format!("按外层长度计算的内层校验：{checksum}（仅供诊断）"),
        ])
    }

    /// Player-facing label for the current head selection.
    pub fn head_label(&self) -> String {
        self.slot_label(TargetSlot::Head)
    }

    /// Player-facing label for the current body selection.
    pub fn body_label(&self) -> String {
        self.slot_label(TargetSlot::Body)
    }
    /// Current body-slot ID, preferring an in-progress body choice over the save.
    pub(crate) fn current_body_id(&self) -> Option<u32> {
        self.draft
            .as_ref()
            .and_then(|draft| draft.intent().body.target_id())
            .or_else(|| self.snapshot.as_ref().and_then(Snapshot::body_id))
    }

    pub fn slot_item(&self, slot: TargetSlot) -> Option<&loadout_domain::Item> {
        let intent = self.draft.as_ref().map(|draft| match slot {
            TargetSlot::Head => &draft.intent().head,
            TargetSlot::Body => &draft.intent().body,
        });
        if let Some(SlotIntent::Set { item }) = intent {
            return self.catalog.get(&item.item_key);
        }
        let snapshot = self.snapshot.as_ref()?;
        let id = match slot {
            TargetSlot::Head => snapshot.head_id(),
            TargetSlot::Body => snapshot.body_id(),
        }?;
        let armor = self.catalog.get_typed(id, ItemType::Armor);
        if slot == TargetSlot::Body {
            return armor;
        }
        match (armor, self.catalog.get_typed(id, ItemType::Helmet)) {
            (Some(_), Some(_)) => None,
            (armor, helmet) => armor.or(helmet),
        }
    }

    pub fn swapped_intent(&self) -> Result<loadout_domain::LoadoutIntent, &'static str> {
        if !self.can_write() || self.draft.is_none() {
            return Err("请先打开可编辑的存档");
        }
        if self.save_in_flight {
            return Err("请等待保存完成");
        }
        if self.body_locked() {
            return Err("请先解锁身体");
        }
        let head = self
            .slot_item(TargetSlot::Head)
            .filter(|item| player_usable(item) && slot_accepts(TargetSlot::Body, item.item_type))
            .ok_or("请先为头部选择可用于身体的护甲")?;
        let body = self
            .slot_item(TargetSlot::Body)
            .filter(|item| player_usable(item) && slot_accepts(TargetSlot::Head, item.item_type))
            .ok_or("当前身体装备不能用于头部")?;
        if head.item_key == body.item_key {
            return Err("两件装备相同");
        }
        Ok(loadout_domain::LoadoutIntent {
            head: SlotIntent::Set {
                item: Self::item_ref(body),
            },
            body: SlotIntent::Set {
                item: Self::item_ref(head),
            },
        })
    }

    pub fn shared_passives(&self) -> Option<String> {
        let head = self.slot_item(TargetSlot::Head)?;
        let body = self.slot_item(TargetSlot::Body)?;
        if head.item_type != ItemType::Armor || body.item_type != ItemType::Armor {
            return None;
        }
        let common = head
            .metadata
            .display_tags()
            .into_iter()
            .filter(|tag| {
                !tag.is_empty()
                    && body
                        .metadata
                        .passive_tags
                        .iter()
                        .any(|other| tag.eq_ignore_ascii_case(other.trim()))
            })
            .collect::<Vec<_>>();
        (!common.is_empty()).then(|| {
            common
                .into_iter()
                .map(loadout_domain::catalog::passive_name)
                .collect::<Vec<_>>()
                .join("、")
        })
    }

    fn slot_label(&self, slot: TargetSlot) -> String {
        if let Some(item) = self.slot_item(slot) {
            return item.label();
        }
        let (intent, disk_id) = match slot {
            TargetSlot::Head => (
                self.draft.as_ref().map(|draft| &draft.intent().head),
                self.snapshot.as_ref().and_then(Snapshot::head_id),
            ),
            TargetSlot::Body => (
                self.draft.as_ref().map(|draft| &draft.intent().body),
                self.snapshot.as_ref().and_then(Snapshot::body_id),
            ),
        };

        match intent {
            Some(SlotIntent::Set { item }) => item.label(),
            _ => match disk_id {
                Some(id)
                    if slot == TargetSlot::Head
                        && self.catalog.get_typed(id, ItemType::Armor).is_some() =>
                {
                    format!("类型不明确 · 0x{id:08X}，请选择装备")
                }
                Some(id) => format!("未知装备 · 0x{id:08X}"),
                None => "未打开存档".to_string(),
            },
        }
    }

    /// Whether the body slot is currently locked against edits.
    pub fn body_locked(&self) -> bool {
        self.draft
            .as_ref()
            .map(|draft| draft.body_locked())
            .unwrap_or(false)
    }

    /// Whether the draft has an unresolved conflict with the disk.
    pub fn in_conflict(&self) -> bool {
        self.draft
            .as_ref()
            .map(|draft| draft.in_conflict())
            .unwrap_or(false)
    }

    /// Whether the draft has an undo step available.
    pub fn can_undo(&self) -> bool {
        self.draft
            .as_ref()
            .map(|draft| draft.can_undo())
            .unwrap_or(false)
    }

    /// Whether the current head selection is a body armor placed in the head slot.
    pub fn head_is_armor_in_helmet_slot(&self) -> bool {
        self.draft
            .as_ref()
            .and_then(|draft| draft.intent().head_item_type())
            .map(|item_type| item_type == ItemType::Armor)
            .unwrap_or(false)
    }

    /// Item key of the current head selection, when set.
    pub fn head_item_key(&self) -> Option<String> {
        match self.draft.as_ref().map(|draft| draft.intent().head.clone()) {
            Some(SlotIntent::Set { item }) => Some(item.item_key),
            _ => None,
        }
    }

    /// Item key of the current body selection, when set.
    pub fn body_item_key(&self) -> Option<String> {
        match self.draft.as_ref().map(|draft| draft.intent().body.clone()) {
            Some(SlotIntent::Set { item }) => Some(item.item_key),
            _ => None,
        }
    }

    pub fn save_presets(&mut self, updated: PresetStore) -> Result<(), String> {
        if let Some(error) = &self.preset_error {
            return Err(error.clone());
        }
        self.workspace
            .save_presets(&updated)
            .map_err(|e| e.to_string())?;
        self.presets = updated;
        Ok(())
    }

    pub fn record_choice(&mut self, key: String) {
        if self.recent_keys.first() == Some(&key) {
            return;
        }
        let mut next = self.recent_keys.clone();
        next.retain(|old| old != &key);
        next.insert(0, key);
        next.truncate(10);
        match self.workspace.set_setting("recent_items", &next.join("\n")) {
            Ok(()) => self.recent_keys = next,
            Err(error) => {
                self.status =
                    StatusLine::error(format!("装备已选择，但最近使用记录未保存：{error}"))
            }
        }
    }

    pub fn toggle_favorite(&mut self, key: &str) {
        let Some(item) = self.catalog.get(key) else {
            return;
        };
        let mut updated = self.catalog.clone();
        updated.set_favorite(key, !item.favorite);
        match self.workspace.save_catalog(&updated) {
            Ok(_) => self.catalog = updated,
            Err(error) => self.status = StatusLine::error(format!("收藏更改未保存：{error}")),
        }
    }

    /// Items matching the browser query for the active target slot.
    pub fn browser_items(&self) -> Vec<&loadout_domain::Item> {
        let query = match self.target_slot {
            TargetSlot::Head => &self.head_query,
            TargetSlot::Body => &self.body_query,
        };
        let filter = loadout_domain::SearchFilter {
            item_type: self.type_filter,
            favorites_only: self.favorites_only,
        };
        let mut items = self.catalog.search(query, &filter);
        if let Some(weight) = self.weight_filter {
            items.retain(|item| {
                item.item_type == ItemType::Armor && item.metadata.weight_class == Some(weight)
            });
        }
        if self.recent_only {
            items.retain(|item| self.recent_keys.contains(&item.item_key));
            items.sort_by_key(|item| {
                self.recent_keys
                    .iter()
                    .position(|key| key == &item.item_key)
            });
            return items;
        }
        // Prefer authoritative items first, then by name.
        items.sort_by(|a, b| {
            b.classification
                .is_authoritative()
                .cmp(&a.classification.is_authoritative())
                .then_with(|| a.display_name.cmp(&b.display_name))
        });
        items
    }

    /// Recompute the diff for the current intent.
    pub fn refresh_diff(&mut self) {
        let (Some(draft), catalog) = (self.draft.as_ref(), &self.catalog) else {
            self.diff = None;
            return;
        };
        match preview_intent(draft.base(), catalog, draft.intent()) {
            Ok(diff) => self.diff = Some(diff),
            Err(error) => {
                self.diff = None;
                self.status = StatusLine::error(format!("无法预览改动：{error}"));
            }
        }
    }

    /// Build an [`ItemRef`] for a catalog item.
    pub fn item_ref(item: &loadout_domain::Item) -> ItemRef {
        ItemRef {
            item_key: item.item_key.clone(),
            id_u32: item.id_u32,
            item_type: item.item_type,
            label_snapshot: if item.display_name.trim().is_empty() {
                format!("未命名护甲 · {}", loadout_domain::ItemId(item.id_u32).hex())
            } else {
                item.display_name.clone()
            },
        }
    }
}

/// Background task results, tagged with the generation they belong to.
pub enum BackgroundResult {
    Opened {
        generation: u64,
        snapshot: Box<Snapshot>,
        path: PathBuf,
    },
    OpenFailed {
        generation: u64,
        message: String,
        length_mismatch: Option<LengthMismatch>,
    },
    ImportPreview(Box<Result<PendingImport, String>>),
    Candidates(Vec<CandidateRow>),
}

/// Spawn a background read of a save file.
pub fn spawn_open_save(
    path: PathBuf,
    canonical_path: PathBuf,
    generation: u64,
    cx: &mut Context<AppState>,
) -> Task<BackgroundResult> {
    cx.background_spawn(async move {
        let bytes = match read_bounded(&canonical_path, MAX_INPUT) {
            Ok(bytes) => bytes,
            Err(message) => {
                return BackgroundResult::OpenFailed {
                    generation,
                    message,
                    length_mismatch: None,
                }
            }
        };
        let digest = sha256_hex(&bytes);
        match SaveImage::decode(bytes.clone()) {
            Ok(image) => {
                let snapshot = Snapshot {
                    raw: image.raw().to_vec(),
                    payload: image.payload().to_vec(),
                    sha256: digest,
                    captured_at: local_io::now_stamp(),
                    path: path.display().to_string(),
                    writable: image.is_writable(),
                    readonly_reason: image.support().detail().map(str::to_string),
                    compatibility_warning: image.compatibility_warning(),
                    outer_crc32: image.outer_crc32(),
                    inner_low32: image.inner_low32(),
                };
                BackgroundResult::Opened {
                    generation,
                    snapshot: Box::new(snapshot),
                    path,
                }
            }
            Err(error) => BackgroundResult::OpenFailed {
                generation,
                message: local_io::describe_decode_error(&error),
                length_mismatch: error.length_mismatch(),
            },
        }
    })
}

/// Spawn a background import of a catalog file.
pub fn spawn_import_catalog(
    path: PathBuf,
    workspace: Workspace,
    cx: &mut Context<AppState>,
) -> Task<BackgroundResult> {
    cx.background_spawn(async move {
        let result = (|| -> Result<PendingImport, String> {
            let bytes = read_bounded(&path, MAX_IMPORT_BYTES)?;
            let file_name = path
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| "catalog".into());
            let is_csv = path
                .extension()
                .map(|extension| extension.eq_ignore_ascii_case("csv"))
                .unwrap_or(false);
            let is_json = path
                .extension()
                .map(|extension| extension.eq_ignore_ascii_case("json"))
                .unwrap_or(false);

            let preview = if is_json {
                match import_v2_json(&bytes, &file_name) {
                    Ok(preview) => preview,
                    Err(v2_error) => import_legacy_json(&bytes, &file_name).map_err(|legacy_error| {
                        format!(
                            "既不是有效的 v2 目录（{v2_error}），也不是旧工具 JSON（{legacy_error}）"
                        )
                    })?,
                }
            } else if is_csv {
                import_legacy_csv(&bytes, &file_name)?
            } else {
                return Err("只支持 .json 或 .csv 目录文件".to_string());
            };

            // Keep the user's original file, untouched, in the workspace.
            let archive = workspace
                .archive_import(&preview.source_file_name, &bytes, &local_io::now_stamp())
                .ok();

            Ok(PendingImport {
                preview,
                resolutions: BTreeMap::new(),
                archive_path: archive,
            })
        })();
        BackgroundResult::ImportPreview(Box::new(result))
    })
}

/// Discover Steam save candidates with a bounded scan of known roots.
pub fn discover_candidates() -> Vec<CandidateRow> {
    local_io::discover_all()
        .into_iter()
        .map(|candidate: SaveCandidate| CandidateRow {
            description: candidate.describe(),
            path: candidate.path,
        })
        .collect()
}

/// Spawn Steam candidate discovery.
pub fn spawn_discover(cx: &mut Context<AppState>) -> Task<BackgroundResult> {
    cx.background_spawn(async move { BackgroundResult::Candidates(discover_candidates()) })
}

/// Apply an import preview into the catalog.
pub fn apply_import(state: &mut AppState, pending: &PendingImport) -> Result<usize, String> {
    let delta = resolve_import(&pending.preview, &pending.resolutions, &state.catalog);
    let before = state.catalog.len();
    let catalog = apply_catalog_delta(&state.catalog, &delta);
    let added = catalog.len().saturating_sub(before);
    state
        .workspace
        .save_catalog(&catalog)
        .map_err(|error| error.to_string())?;
    state.catalog = catalog;
    Ok(added)
}

/// Run the polling loop for the watched file.
pub fn spawn_watch(
    state: &WeakEntity<AppState>,
    generation: u64,
    cx: &mut Context<AppState>,
) -> Task<()> {
    let weak = state.clone();
    cx.spawn(
        async move |_view: WeakEntity<AppState>, cx: &mut AsyncApp| {
            loop {
                cx.background_executor()
                    .timer(local_io::POLL_INTERVAL)
                    .await;
                let Some(entity) = weak.upgrade() else {
                    return;
                };
                let reader = entity.update(cx, |state, _| {
                    (state.watching && state.reader.generation().0 == generation)
                        .then(|| state.reader.clone())
                });
                let Some(mut reader) = reader else {
                    return;
                };
                // Disk reads, SHA-256 and decoding must never block input or paint.
                let (reader, event) = cx
                    .background_spawn(async move {
                        let event = reader.poll(Instant::now());
                        (reader, event)
                    })
                    .await;
                let _ = weak.update(cx, |state, cx| {
                    if !state.watching
                        || state.reader.generation().0 != generation
                        || !state.reader.apply_poll(reader)
                    {
                        return;
                    }
                    if let Some(event) = event {
                        handle_monitor_event(state, event, cx);
                    }
                });
            }
        },
    )
}

/// React to one monitoring event.
pub fn handle_monitor_event(state: &mut AppState, event: MonitorEvent, cx: &mut Context<AppState>) {
    if event.generation() != state.reader.generation() {
        return;
    }
    match event {
        MonitorEvent::Snapshot {
            identity,
            snapshot,
            changed,
            ..
        } => {
            state.restore_target = Some(identity.canonical);
            let recovered = state.length_mismatch.take().is_some();
            state.last_disk_revision = Some(snapshot.sha256.clone());
            if !changed {
                if recovered {
                    state.status = StatusLine::info("存档已恢复为上次读取成功的版本");
                    cx.notify();
                }
                return;
            }
            match state.draft.as_mut() {
                Some(draft) if draft.is_dirty() => {
                    // A dirty draft must never be silently rebased.
                    draft.mark_conflict(snapshot.as_ref(), local_io::now_stamp());
                    state.status = StatusLine::error(
                        "存档已被其他程序修改。你的选择已保留，可另存副本或确认后写入最新存档"
                            .to_string(),
                    );
                }
                Some(draft) => {
                    draft.abandon_to((*snapshot).clone());
                    state.snapshot = Some((*snapshot).clone());
                    state.refresh_diff();
                    state.status = StatusLine::info("已读取最新存档".to_string());
                }
                None => {
                    state.snapshot = Some((*snapshot).clone());
                    state.status = StatusLine::info("已读取最新存档");
                }
            }
            cx.notify();
        }
        MonitorEvent::Pending { reason, .. } => {
            let note = format!("等待写入完成：{reason}");
            if state.last_verify_note.as_ref() == Some(&note) {
                return;
            }
            state.last_verify_note = Some(note);
            cx.notify();
        }
        MonitorEvent::ReadError {
            message,
            length_mismatch,
            ..
        } => {
            let status = StatusLine::error(if length_mismatch.is_some() {
                format!("{message}；仅可诊断，未打开此版本。")
            } else {
                format!("无法读取存档：{message}")
            });
            let diagnostic_changed =
                length_mismatch.is_some() && state.length_mismatch != length_mismatch;
            if state.status == status && !diagnostic_changed {
                return;
            }
            if diagnostic_changed {
                state.length_mismatch = length_mismatch;
                state.restore_target = state
                    .reader
                    .identity()
                    .map(|identity| identity.canonical.clone());
            }
            state.status = status;
            cx.notify();
        }
    }
}

/// Run a write-back on the background executor.
pub fn spawn_commit(
    prepared: PreparedCommit,
    backup_root: PathBuf,
    mode: CommitMode,
    cx: &mut Context<AppState>,
) -> Task<Result<CommitReceipt, String>> {
    cx.background_spawn(async move {
        match mode {
            CommitMode::Safe => commit_to_source(&prepared, &backup_root),
            CommitMode::ForceLatest => commit_to_source_force_latest(&prepared, &backup_root),
        }
        .map_err(|error| error.to_string())
    })
}

/// Restore a whole backup over the target on the background executor.
///
/// `restore_backup` always writes a safety copy of what it replaces, so this is
/// not a destructive one-way door even though it replaces the entire file.
pub fn spawn_restore(
    backup_path: PathBuf,
    target: PathBuf,
    backup_root: PathBuf,
    cx: &mut Context<AppState>,
) -> Task<Result<CommitReceipt, String>> {
    cx.background_spawn(async move {
        restore_backup(&backup_path, &target, &backup_root).map_err(|error| error.to_string())
    })
}

/// List the backups available for restoring, newest first.
pub fn list_backups(state: &AppState) -> Vec<BackupEntry> {
    state.workspace.list_backups()
}

/// Run a save-as on the background executor.
pub fn spawn_copy(
    prepared: PreparedCommit,
    target: PathBuf,
    cx: &mut Context<AppState>,
) -> Task<Result<CopyReceipt, String>> {
    cx.background_spawn(
        async move { save_copy(&prepared, &target).map_err(|error| error.to_string()) },
    )
}

/// Prepare the exact preview revision. A safe commit still checks the live file
/// before writing, and force-latest still applies the intent to a fresh image.
pub fn spawn_prepare(
    path: PathBuf,
    snapshot: Snapshot,
    diff: HumanReadableDiff,
    generation: u64,
    cx: &mut Context<AppState>,
) -> Task<Result<PreparedCommit, String>> {
    cx.background_spawn(async move {
        let image = SaveImage::decode(snapshot.raw.clone()).map_err(|error| error.to_string())?;
        prepare_commit(&path, &snapshot, &image, &diff.patches, &diff, generation)
            .map_err(|error| error.to_string())
    })
}

fn verified_receipt_image(receipt: &CommitReceipt) -> Result<SaveImage, String> {
    let raw = read_bounded(&receipt.source_path, MAX_INPUT)
        .map_err(|error| format!("回读失败：{error}"))?;
    let actual_sha256 = sha256_hex(&raw);
    if actual_sha256 != receipt.output_sha256 {
        return Err(format!(
            "回读摘要不一致：预期 {}，实际 {}",
            receipt.output_sha256, actual_sha256
        ));
    }
    SaveImage::decode(raw).map_err(|error| format!("回读内容无法解码：{error}"))
}

impl AppState {
    /// Record a verified write-back for the document generation that started it.
    pub fn record_commit(&mut self, generation: u64, receipt: CommitReceipt) {
        self.save_in_flight = false;
        self.last_verify_note = Some(receipt.detail.clone());
        self.last_commit = Some(receipt.clone());

        if self.reader.generation().0 != generation {
            return;
        }

        if receipt.is_verified() {
            let Some(current_path) = self.snapshot.as_ref().map(|snapshot| &snapshot.path) else {
                self.status = StatusLine::error("写回完成，但当前文档已关闭".to_string());
                return;
            };
            if std::path::Path::new(current_path) != receipt.source_path.as_path() {
                self.status = StatusLine::error("写回完成，但当前已打开另一份存档".to_string());
                return;
            }
            match verified_receipt_image(&receipt) {
                Ok(image) => {
                    if let (Some(draft), Some(snapshot)) =
                        (self.draft.as_mut(), self.snapshot.as_mut())
                    {
                        let committed = Snapshot {
                            raw: image.raw().to_vec(),
                            payload: image.payload().to_vec(),
                            sha256: receipt.output_sha256.clone(),
                            captured_at: receipt.committed_at.clone(),
                            path: receipt.source_path.display().to_string(),
                            writable: image.is_writable(),
                            readonly_reason: image.support().detail().map(str::to_string),
                            compatibility_warning: image.compatibility_warning(),
                            outer_crc32: image.outer_crc32(),
                            inner_low32: image.inner_low32(),
                        };
                        *snapshot = committed.clone();
                        draft.accept_committed(committed);
                        self.reader.seed_accepted(receipt.output_sha256.clone());
                        self.last_disk_revision = Some(receipt.output_sha256.clone());
                        self.length_mismatch = None;
                        self.status = StatusLine::info(format!(
                            "{}；备份：{}",
                            receipt.outcome.label(),
                            receipt
                                .backup_path
                                .as_ref()
                                .map(|path| path.display().to_string())
                                .unwrap_or_else(|| "（无）".into())
                        ));
                    }
                }
                Err(message) => {
                    self.status = StatusLine::error(format!("无法读取写回后的存档：{message}"));
                }
            }
        } else {
            self.status =
                StatusLine::error(format!("{}：{}", receipt.outcome.label(), receipt.detail));
        }

        self.refresh_diff();
    }

    /// Record a completed restore for the document generation that started it.
    pub fn record_restore(&mut self, generation: u64, receipt: CommitReceipt) {
        self.save_in_flight = false;
        self.last_verify_note = Some(receipt.detail.clone());
        self.last_commit = Some(receipt.clone());

        if self.reader.generation().0 != generation {
            return;
        }

        if receipt.is_verified() {
            let Some(current_path) = self.restore_target.as_ref() else {
                self.status = StatusLine::error("恢复完成，但当前文档已关闭".to_string());
                return;
            };
            if current_path != &receipt.source_path
                && receipt.source_path.canonicalize().ok().as_ref() != Some(current_path)
            {
                self.status = StatusLine::error("恢复完成，但当前已打开另一份存档".to_string());
                return;
            }
            match verified_receipt_image(&receipt) {
                Ok(image) => {
                    let snapshot = Snapshot {
                        raw: image.raw().to_vec(),
                        payload: image.payload().to_vec(),
                        sha256: receipt.output_sha256.clone(),
                        captured_at: receipt.committed_at.clone(),
                        path: receipt.source_path.display().to_string(),
                        writable: image.is_writable(),
                        readonly_reason: image.support().detail().map(str::to_string),
                        compatibility_warning: image.compatibility_warning(),
                        outer_crc32: image.outer_crc32(),
                        inner_low32: image.inner_low32(),
                    };
                    self.reader.seed_accepted(snapshot.sha256.clone());
                    self.last_disk_revision = Some(snapshot.sha256.clone());
                    self.length_mismatch = None;
                    self.draft = Some(Draft::new(snapshot.clone()));
                    self.snapshot = Some(snapshot);
                    self.status = StatusLine::info(format!(
                        "{}；恢复前副本：{}",
                        receipt.outcome.label(),
                        receipt
                            .backup_path
                            .as_ref()
                            .map(|path| path.display().to_string())
                            .unwrap_or_else(|| "（无）".into())
                    ));
                }
                Err(message) => {
                    self.status = StatusLine::error(format!("无法读取恢复后的存档：{message}"));
                }
            }
        } else {
            self.status =
                StatusLine::error(format!("{}：{}", receipt.outcome.label(), receipt.detail));
        }
        self.refresh_diff();
    }

    /// Record a save-as receipt. The source is untouched, so nothing else changes.
    pub fn record_copy(&mut self, receipt: CopyReceipt) {
        self.status = StatusLine::info(format!(
            "已另存到 {}（{}）；源文件未改动",
            receipt.target_path.display(),
            format_bytes(receipt.bytes_written)
        ));
        self.last_copy = Some(receipt);
    }
}

/// Build a preset from the current draft intent.
pub fn preset_from_draft(
    state: &AppState,
    name: impl Into<String>,
    preset_id: impl Into<String>,
) -> Option<LoadoutPreset> {
    let draft = state.draft.as_ref()?;
    if !draft.is_dirty() {
        return None;
    }
    Some(LoadoutPreset::from_intent(
        preset_id,
        name,
        draft.intent(),
        local_io::now_stamp(),
    ))
}

/// Whether the given ID may be placed in the given slot.
pub fn slot_accepts(slot: TargetSlot, item_type: ItemType) -> bool {
    match slot {
        // The head slot accepts body armor: that is the whole point of this tool.
        TargetSlot::Head => matches!(item_type, ItemType::Armor | ItemType::Helmet),
        TargetSlot::Body => matches!(item_type, ItemType::Armor),
    }
}

/// Human-readable description of why a type cannot go in a slot.
pub fn slot_rejection(slot: TargetSlot, item_type: ItemType) -> String {
    match (slot, item_type) {
        (TargetSlot::Head, ItemType::Cape) => "披风不能放入头部槽位".into(),
        (TargetSlot::Head, ItemType::PrimaryWeapon) => "主要武器不能放入头部槽位".into(),
        (TargetSlot::Head, ItemType::SecondaryWeapon) => "副武器不能放入头部槽位".into(),
        (TargetSlot::Head, ItemType::Unknown) => "目录未提供可用装备类型，不能放入头部槽位".into(),
        (TargetSlot::Body, ItemType::Helmet) => "头盔不能放入身体槽位".into(),
        (TargetSlot::Body, ItemType::PrimaryWeapon) => "主要武器不能放入身体槽位".into(),
        (TargetSlot::Body, ItemType::SecondaryWeapon) => "副武器不能放入身体槽位".into(),
        (TargetSlot::Body, ItemType::Cape) => "披风不能放入身体槽位".into(),
        (TargetSlot::Body, ItemType::Unknown) => "目录未提供可用装备类型，不能放入身体槽位".into(),
        _ => "该类型不能放入此槽位".into(),
    }
}

/// Whether an item is safe to apply in player mode.
pub fn player_usable(item: &loadout_domain::Item) -> bool {
    loadout_domain::is_player_usable(item.item_type, item.classification)
}

/// The generation to use for a newly opened document.
pub fn next_generation(state: &mut AppState) -> u64 {
    state.reader.generation().0 + 1
}

/// Format a byte count for the UI.
pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}
