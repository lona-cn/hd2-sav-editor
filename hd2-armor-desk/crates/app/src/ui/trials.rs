//! Personal observations, deliberately kept outside presets and save data.
use super::state::{AppState, TargetSlot};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogAction, DialogFooter};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::WindowExt as _;
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, App, AppContext as _, Entity, InteractiveElement as _,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window,
};
use serde::{Deserialize, Serialize};
use std::{cell::Cell, path::Path, rc::Rc};

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
enum Outcome {
    Untested,
    Observed,
    NotObserved,
    Uncertain,
}

const RESULTS: [(Outcome, &str); 4] = [
    (Outcome::Untested, "未测试"),
    (Outcome::Observed, "观察到效果"),
    (Outcome::NotObserved, "未观察到效果"),
    (Outcome::Uncertain, "无法判断"),
];

#[derive(Clone, Serialize, Deserialize)]
struct Trial {
    pair: [String; 2],
    version: String,
    date: String,
    conditions: String,
    result: Outcome,
    notes: String,
}

const MAX_BYTES: usize = 4 * 1024 * 1024;

fn load(path: &Path) -> Result<Vec<Trial>, String> {
    if !path.try_exists().map_err(|e| e.to_string())? {
        return Ok(vec![]);
    }
    let bytes = local_io::read_bounded(path, MAX_BYTES)?;
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

fn save(path: &Path, trials: &[Trial]) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(trials).map_err(|e| e.to_string())?;
    if bytes.len() > MAX_BYTES {
        return Err("实测记录总大小超过 4 MiB".into());
    }
    local_io::atomic_write(path, &bytes).map_err(|e| e.to_string())
}

#[derive(Clone)]
struct Form {
    fields: [Entity<InputState>; 4],
    editing: Rc<Cell<Option<usize>>>,
    result: Rc<Cell<Outcome>>,
    deleting: Rc<Cell<bool>>,
}

impl Form {
    fn fill(&self, record: Option<(usize, &Trial)>, window: &mut Window, cx: &mut App) {
        self.editing.set(record.map(|(index, _)| index));
        self.deleting.set(false);
        self.result
            .set(record.map_or(Outcome::Untested, |(_, r)| r.result));
        let fields = match record {
            Some((_, r)) => [
                r.version.clone(),
                r.date.clone(),
                r.conditions.clone(),
                r.notes.clone(),
            ],
            None => [
                String::new(),
                local_io::iso_stamp()[..10].to_owned(),
                String::new(),
                String::new(),
            ],
        };
        for (input, value) in self.fields.iter().zip(fields) {
            input.update(cx, |i, cx| i.set_value(value, window, cx));
        }
        window.refresh();
    }
}

pub fn open(state: &AppState, window: &mut Window, cx: &mut App) {
    let (Some(head), Some(body)) = (
        state.slot_item(TargetSlot::Head),
        state.slot_item(TargetSlot::Body),
    ) else {
        window.push_notification(Notification::new().message("请先选好两个部位的装备"), cx);
        return;
    };
    let pair = [head.item_key.clone(), body.item_key.clone()];
    let summary = format!("头部：{} · 身体：{}", head.label(), body.label());
    let path = state.workspace.root().join("trials.json");
    let records = match load(&path) {
        Ok(r) => Rc::new(r),
        Err(e) => {
            window.push_notification(
                Notification::new().message(format!("无法读取实测记录：{e}")),
                cx,
            );
            return;
        }
    };
    let labels = ["游戏版本", "测试日期（默认 UTC）", "测试条件", "备注"];
    let form = Form {
        fields: labels.map(|label| cx.new(|cx| InputState::new(window, cx).placeholder(label))),
        editing: Rc::new(Cell::new(None)),
        result: Rc::new(Cell::new(Outcome::Untested)),
        deleting: Rc::new(Cell::new(false)),
    };
    form.fill(None, window, cx);
    window.open_dialog(cx, move |dialog, _, _| {
        let form = form.clone();
        let records = records.clone();
        let pair = pair.clone();
        let path = path.clone();
        let deleting = form.deleting.get();
        let editing = form.editing.get();
        let mut dialog = dialog
            .width(px(630.))
            .title("个人实测记录")
            .child(summary.clone());
        if deleting {
            dialog = dialog.child("确认删除刚才选中的实测记录？关闭窗口可取消。");
        } else {
            dialog = dialog
                .child(
                    div()
                        .id("trial-list")
                        .max_h(px(88.))
                        .overflow_y_scroll()
                        .children(
                            records
                                .iter()
                                .enumerate()
                                .rev()
                                .filter(|(_, r)| r.pair == pair)
                                .map(|(index, r)| {
                                    let form = form.clone();
                                    let records = records.clone();
                                    let label = RESULTS[r.result as usize].1;
                                    Button::new(SharedString::from(format!("edit-trial-{index}")))
                                        .debug_selector(move || format!("edit-trial-{index}"))
                                        .label(format!("{} · {} · {label}", r.date, r.version))
                                        .ghost()
                                        .on_click(move |_, w, c| {
                                            form.fill(Some((index, &records[index])), w, c)
                                        })
                                }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .items_center()
                        .child(if editing.is_some() {
                            "编辑记录"
                        } else {
                            "新增记录"
                        })
                        .when(editing.is_some(), |row| {
                            let reset = form.clone();
                            let remove = form.deleting.clone();
                            row.child(
                                Button::new("new-trial")
                                    .label("新增")
                                    .on_click(move |_, w, c| reset.fill(None, w, c)),
                            )
                            .child(
                                Button::new("remove-trial")
                                    .debug_selector(|| "remove-trial".into())
                                    .label("删除")
                                    .on_click(move |_, w, _| {
                                        remove.set(true);
                                        w.refresh();
                                    }),
                            )
                        }),
                )
                .children(form.fields.iter().zip(labels).map(|(input, label)| {
                    div()
                        .flex()
                        .gap_2()
                        .items_center()
                        .child(label)
                        .child(div().flex_1().child(Input::new(input).aria_label(label)))
                }))
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .children(RESULTS.into_iter().enumerate().map(
                            |(index, (result, label))| {
                                let value = form.result.clone();
                                Button::new(SharedString::from(format!("trial-result-{index}")))
                                    .debug_selector(move || format!("trial-result-{index}"))
                                    .label(label)
                                    .when(value.get() == result, |b| b.primary())
                                    .on_click(move |_, w, _| {
                                        value.set(result);
                                        w.refresh();
                                    })
                            },
                        )),
                );
        }
        dialog
            .footer(
                DialogFooter::new().child(
                    DialogAction::new().child(
                        Button::new("ok")
                            .debug_selector(|| "save-trial".into())
                            .label(if deleting {
                                "确认删除"
                            } else {
                                "保存记录"
                            }),
                    ),
                ),
            )
            .on_ok(move |_, window, cx| {
                let mut next = (*records).clone();
                let [version, date, conditions, notes] = form
                    .fields
                    .each_ref()
                    .map(|f| f.read(cx).value().trim().to_string());
                let record = Trial {
                    pair: pair.clone(),
                    version,
                    date,
                    conditions,
                    notes,
                    result: form.result.get(),
                };
                match editing {
                    Some(i) if deleting => {
                        next.remove(i);
                    }
                    Some(i) => next[i] = record,
                    None => next.push(record),
                }
                if let Err(e) = save(&path, &next) {
                    window.push_notification(
                        Notification::new().message(format!("记录未保存：{e}")),
                        cx,
                    );
                    return false;
                }
                true
            })
    });
}
