//! 游戏根目录白名单的草稿、文件选择和本机预览。

use super::*;
use crate::config::{RootSaveRule, normalize_root_save_rules};

const NUMBER: &str = "{数字}";

#[derive(Clone, Debug, Default)]
pub(in crate::ui) struct RootSaveEditor {
    inactive_paths: Vec<SavePathDraft>,
    pub(super) rows_revision: i32,
    browse: Option<u64>,
    pub(super) conversion: Option<NumberConversion>,
    pub(super) preview: Option<RootPreview>,
    pub(super) browse_error: String,
}

#[derive(Clone, Debug)]
pub(super) struct NumberConversion {
    pub(super) index: usize,
    pub(super) sample: String,
    pub(super) options: Vec<String>,
}

#[derive(Clone, Debug)]
pub(super) struct RootPreview {
    request: u64,
    pub(super) game_dir: String,
    pub(super) text: String,
}

#[derive(Debug, Clone)]
pub enum RootSaveEvent {
    Toggle(bool),
    Add(i32),
    Remove(usize),
    Edit(usize, String),
    Browse(usize),
    Picked(u64, usize, String, Result<Option<String>, String>),
    Convert(usize),
    Preview,
    Previewed(u64, Result<Vec<String>, String>),
}

pub(super) fn root_entry(paths: &[SavePathDraft]) -> Option<&SavePathDraft> {
    paths.iter().find(|path| path.kind == "root_whitelist")
}

pub(super) fn rule_kind(rule: &RootSaveRule) -> i32 {
    match rule {
        RootSaveRule::File { .. } => 0,
        RootSaveRule::Folder { .. } => 1,
        RootSaveRule::Numbered { .. } => 2,
    }
}

fn rule_with_path(kind: i32, path: String) -> RootSaveRule {
    match kind {
        1 => RootSaveRule::Folder { path },
        2 => RootSaveRule::Numbered { path },
        _ => RootSaveRule::File { path },
    }
}

impl RootSaveEditor {
    pub(in crate::ui) fn invalidate_location(&mut self) {
        self.rules_changed(false);
    }

    fn rules_changed(&mut self, rebuild: bool) {
        self.preview = None;
        self.browse = None;
        self.conversion = None;
        self.browse_error.clear();
        if rebuild {
            self.rows_revision = self.rows_revision.wrapping_add(1);
        }
    }
}

impl App {
    pub(super) fn update_root_saves(&mut self, event: RootSaveEvent) -> Task<Message> {
        let game_dir = self.selected_game().map(|game| game.game_dir.clone());
        if matches!(event, RootSaveEvent::Picked(..)) {
            self.picking = false;
        }
        let Some(draft) = self.draft.as_mut() else {
            return Task::none();
        };
        let editor = &mut draft.root_save_editor;
        if let RootSaveEvent::Toggle(enabled) = event {
            if root_entry(&draft.save_paths).is_some() != enabled {
                std::mem::swap(&mut draft.save_paths, &mut editor.inactive_paths);
                if enabled && draft.save_paths.is_empty() {
                    draft.save_paths.push(SavePathDraft {
                        kind: "root_whitelist".into(),
                        path: ".".into(),
                        ..Default::default()
                    });
                }
                editor.rules_changed(true);
            }
            return Task::none();
        }
        let Some(root) = draft
            .save_paths
            .iter_mut()
            .find(|p| p.kind == "root_whitelist")
        else {
            return Task::none();
        };

        match event {
            RootSaveEvent::Toggle(_) => unreachable!(),
            RootSaveEvent::Add(kind) => {
                root.rules.push(rule_with_path(kind, String::new()));
                editor.rules_changed(true);
            }
            RootSaveEvent::Remove(index) if index < root.rules.len() => {
                root.rules.remove(index);
                editor.rules_changed(true);
            }
            RootSaveEvent::Edit(index, path) if index < root.rules.len() => {
                let rule = &mut root.rules[index];
                *rule = rule_with_path(rule_kind(rule), path);
                editor.rules_changed(false);
            }
            RootSaveEvent::Browse(index) if index < root.rules.len() => {
                let Some(game_dir) = game_dir.filter(|dir| !dir.is_empty()) else {
                    editor.browse_error = "请先保存可用的游戏根目录。".into();
                    return Task::none();
                };
                if self.picking || !matches!(self.picker, Some(Ok(()))) {
                    return Task::none();
                }
                let kind = rule_kind(&root.rules[index]);
                let start = PathBuf::from(&game_dir);
                let request = match kind {
                    1 => crate::picker::Request::folder("选择游戏根目录内的文件夹", Some(start)),
                    2 => crate::picker::Request::file("选择一个带编号的样例文件", Some(start)),
                    _ => crate::picker::Request::file("选择游戏根目录内的文件", Some(start)),
                };
                self.picking = true;
                self.root_save_request = self.root_save_request.wrapping_add(1);
                let id = self.root_save_request;
                editor.browse = Some(id);
                editor.browse_error.clear();
                let directory = game_dir.clone();
                return Task::perform(
                    async move {
                        let Some(picked) = crate::picker::pick(request).await? else {
                            return Ok(None);
                        };
                        tokio::task::spawn_blocking(move || {
                            picked_relative(Path::new(&directory), &picked, kind).map(Some)
                        })
                        .await
                        .map_err(|e| format!("读取所选位置失败：{e}"))?
                    },
                    move |result| {
                        Message::RootSave(RootSaveEvent::Picked(id, index, game_dir, result))
                    },
                );
            }
            RootSaveEvent::Picked(id, index, dir, result)
                if editor.browse == Some(id)
                    && game_dir.as_deref() == Some(dir.as_str())
                    && index < root.rules.len() =>
            {
                editor.browse = None;
                let sample = match result {
                    Ok(Some(path)) => path,
                    Ok(None) => return Task::none(),
                    Err(error) => {
                        editor.browse_error = error;
                        return Task::none();
                    }
                };
                let kind = rule_kind(&root.rules[index]);
                let options = if kind == 1 {
                    vec![]
                } else {
                    numbered_options(&sample)
                };
                if kind == 2 && options.is_empty() {
                    editor.conversion = None;
                    editor.browse_error = "样例文件名没有可替换的 ASCII 数字段（0–9）。".into();
                    return Task::none();
                }
                if kind == 2 {
                    editor.conversion = Some(NumberConversion {
                        index,
                        sample,
                        options,
                    });
                    return Task::none();
                }
                root.rules[index] = rule_with_path(kind, sample.clone());
                editor.rules_changed(true);
                if !options.is_empty() {
                    editor.conversion = Some(NumberConversion {
                        index,
                        sample,
                        options,
                    });
                }
                return self.update_root_saves(RootSaveEvent::Preview);
            }
            RootSaveEvent::Convert(option) => {
                if let Some(choice) = &editor.conversion
                    && let Some(path) = choice.options.get(option)
                {
                    root.rules[choice.index] = rule_with_path(2, path.clone());
                    editor.rules_changed(true);
                    return self.update_root_saves(RootSaveEvent::Preview);
                }
            }
            RootSaveEvent::Preview => {
                let Some(game_dir) = game_dir else {
                    return Task::none();
                };
                let rules = match normalize_root_save_rules(&root.rules) {
                    Ok(rules) if !game_dir.is_empty() => rules,
                    result => {
                        editor.preview = Some(RootPreview {
                            request: 0,
                            game_dir,
                            text: result
                                .err()
                                .unwrap_or_else(|| "请先保存可用的游戏根目录。".into()),
                        });
                        return Task::none();
                    }
                };
                self.root_save_request = self.root_save_request.wrapping_add(1);
                let request = self.root_save_request;
                editor.preview = Some(RootPreview {
                    request,
                    game_dir,
                    text: "正在读取本机存档…".into(),
                });
                let socket = self.daemon_socket.clone();
                let params = crate::rpc::params([
                    ("id", serde_json::json!(draft.game_id)),
                    ("rules", serde_json::json!(rules)),
                ]);
                return Task::perform(
                    async move {
                        let result = daemon_startup::root_save_call(
                            &socket,
                            "game.preview_root_saves",
                            params,
                        )
                        .await?;
                        serde_json::from_value(result).map_err(|e| format!("预览响应无效：{e}"))
                    },
                    move |result| Message::RootSave(RootSaveEvent::Previewed(request, result)),
                );
            }
            RootSaveEvent::Previewed(id, result) => {
                if let Some(preview) = &mut editor.preview
                    && preview.request == id
                    && game_dir.as_ref() == Some(&preview.game_dir)
                {
                    preview.text = match result {
                        Ok(files) if files.is_empty() => "没有命中的本机文件。".into(),
                        Ok(files) => {
                            let shown = files.len().min(50);
                            let caption = if shown == files.len() {
                                format!("命中 {shown} 个文件：")
                            } else {
                                format!("命中 {} 个文件（显示前 {shown} 个）：", files.len())
                            };
                            format!("{caption}\n{}", files[..shown].join("\n"))
                        }
                        Err(e) => format!("预览失败：{e}"),
                    };
                }
            }
            _ => {}
        }
        Task::none()
    }
}

fn picked_relative(root: &Path, picked: &Path, kind: i32) -> Result<String, String> {
    let err = || "请选择游戏根目录内的真实文件或子文件夹。".to_string();
    let root = std::path::absolute(root).map_err(|_| err())?;
    let relative = picked.strip_prefix(&root).map_err(|_| err())?;
    let canonical_root = root.canonicalize().map_err(|_| err())?;
    let canonical = picked.canonicalize().map_err(|_| err())?;
    let expected_kind = if kind == 1 {
        canonical.is_dir()
    } else {
        canonical.is_file()
    };
    if !expected_kind || !canonical.starts_with(&canonical_root) {
        return Err(err());
    }
    let mut current = root.to_path_buf();
    let mut components = Vec::new();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(err());
        };
        current.push(name);
        let meta = current.symlink_metadata().map_err(|_| err())?;
        if meta.is_symlink() {
            return Err(err());
        }
        let name = name
            .to_str()
            .filter(|name| !name.contains('\\'))
            .ok_or_else(err)?;
        components.push(name);
    }
    // A numbered sample is an ordinary file until the user chooses a template.
    let path = components.join("/");
    Ok(rule_with_path(i32::from(kind == 1), path)
        .normalized()?
        .path()
        .into())
}

fn numbered_options(path: &str) -> Vec<String> {
    let name_start = path.rfind('/').map_or(0, |index| index + 1);
    let mut options = Vec::new();
    let mut start = None;
    for (offset, byte) in path
        .bytes()
        .enumerate()
        .skip(name_start)
        .chain([(path.len(), 0)])
    {
        if byte.is_ascii_digit() {
            start.get_or_insert(offset);
        } else if let Some(first) = start.take() {
            let option = format!("{}{NUMBER}{}", &path[..first], &path[offset..]);
            if (RootSaveRule::Numbered {
                path: option.clone(),
            })
            .normalized()
            .is_ok()
            {
                options.push(option);
            }
        }
    }
    options
}

pub(super) fn wire(window: &AppWindow) {
    use RootSaveEvent::*;
    let board = window.global::<RootSaveBoard>();
    let send = |event| dispatch(Message::RootSave(event));
    board.on_toggled(move |value| send(Toggle(value)));
    board.on_add_rule(move |kind| send(Add(kind)));
    board.on_remove_rule(move |index| send(Remove(index as usize)));
    board.on_edit_rule(move |index, path| send(Edit(index as usize, path.to_string())));
    board.on_browse_rule(move |index| send(Browse(index as usize)));
    board.on_convert(move |index| send(Convert(index as usize)));
    board.on_preview_requested(move || send(Preview));
}

pub(super) fn render(ui: &Ui) {
    use slint::{ModelRc, SharedString, VecModel};
    let board = ui.window.global::<RootSaveBoard>();
    let state = ui
        .app
        .draft
        .as_ref()
        .and_then(|draft| Some((root_entry(&draft.save_paths)?, &draft.root_save_editor)));
    board.set_enabled(state.is_some());
    let Some((root, editor)) = state else {
        if board.get_detail_seed() != -1 {
            board.set_rows(ModelRc::default());
            board.set_detail_seed(-1);
            board.set_validation("".into());
            board.set_preview("".into());
            board.set_browse_error("".into());
            board.set_sample("".into());
            board.set_conversions(ModelRc::default());
        }
        return;
    };
    if board.get_detail_seed() != ui.detail_seed
        || board.get_rows_revision() != editor.rows_revision
    {
        let rows = root
            .rules
            .iter()
            .map(|rule| RootSaveRow {
                kind: rule_kind(rule),
                path: rule.path().into(),
            })
            .collect::<Vec<_>>();
        board.set_rows(ModelRc::new(VecModel::from(rows)));
        board.set_rows_revision(editor.rows_revision);
        board.set_detail_seed(ui.detail_seed);
    }
    let validation = root
        .rules
        .iter()
        .enumerate()
        .find_map(|(index, rule)| {
            rule.normalized()
                .err()
                .map(|e| format!("规则 {}：{e}", index + 1))
        })
        .or_else(|| {
            root.rules
                .is_empty()
                .then(|| "根目录白名单至少需要一条规则。".into())
        });
    board.set_validation(validation.unwrap_or_default().into());
    board.set_browse_error(editor.browse_error.as_str().into());
    let sample = editor.conversion.as_ref().map_or("", |c| c.sample.as_str());
    if board.get_sample() != sample {
        board.set_sample(sample.into());
        let options = editor
            .conversion
            .iter()
            .flat_map(|c| &c.options)
            .map(|option| SharedString::from(option.as_str()))
            .collect::<Vec<_>>();
        board.set_conversions(ModelRc::new(VecModel::from(options)));
    }
    let game_dir = ui.app.selected_game().map(|game| &game.game_dir);
    let preview = editor
        .preview
        .as_ref()
        .filter(|p| Some(&p.game_dir) == game_dir);
    board.set_preview(preview.map_or("", |p| p.text.as_str()).into());
}

#[cfg(test)]
mod tests;
