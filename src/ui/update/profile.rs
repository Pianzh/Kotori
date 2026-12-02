//! 单游戏设置页那些"改一笔就自动保存"的消息。
//!
//! 十二个分支长得一模一样:把值写进草稿的某个字段,然后安排一次防抖保存。它们原来
//! 挤在 `update/mod.rs` 的 match 里,而那一刀把 `mod.rs` 顶过了 500 行的硬线
//! (AGENTS.md),于是整族搬出来。
//!
//! ⚠ 这一族**只碰草稿**:真正落盘是 [`App::schedule_auto_save`] 之后的事;而"切了
//! 游戏之后那笔怎么补发"就在本文件的 `profile_saved` 里(见 BUG-18)。

use super::super::*;

impl App {
    /// 更新草稿里那一个字段,然后安排一次防抖保存。
    ///
    /// 调用方(`update/mod.rs` 的 match)只把这一族消息递进来 —— 认不出的那些回
    /// `Task::none()`,什么都不做。
    pub(super) fn update_profile_edit(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::AlgoChanged(v) => {
                if let Some(d) = &mut self.draft {
                    d.algo = v;
                }
            }
            Message::SharpnessChanged(v) => {
                if let Some(d) = &mut self.draft {
                    d.sharpness = v.round() as u32;
                }
            }
            Message::InternalWChanged(v) => {
                if let Some(d) = &mut self.draft {
                    d.internal_w = v;
                }
            }
            Message::InternalHChanged(v) => {
                if let Some(d) = &mut self.draft {
                    d.internal_h = v;
                }
            }
            Message::OutputWChanged(v) => {
                if let Some(d) = &mut self.draft {
                    d.output_w = v;
                }
            }
            Message::OutputHChanged(v) => {
                if let Some(d) = &mut self.draft {
                    d.output_h = v;
                }
            }
            Message::ScaleRatioChanged(v) => {
                if let Some(d) = &mut self.draft {
                    d.scale_ratio = v;
                }
            }
            Message::FullscreenToggled(v) => {
                if let Some(d) = &mut self.draft {
                    d.fullscreen = v;
                }
            }
            Message::FramerateChanged(v) => {
                if let Some(d) = &mut self.draft {
                    d.framerate = v;
                }
            }
            Message::ExePathChanged(v) => {
                if let Some(d) = &mut self.draft {
                    d.exe = v;
                    // 路径改了，旧的外置盘引用跟着作废（与 `update::settings` 里
                    // `GameDirChanged` 同一条理由：它已经不再指向这条路径了）。
                    d.exe_mount = MountRef::default();
                }
                // ⚠ 路径那一组归页面上的「保存路径」按钮，**不排自动保存** —— 提前返回，
                // 别掉进下面那句统一的 `schedule_auto_save()`。
                return Task::none();
            }
            Message::LaunchArgsChanged(v) => {
                if let Some(d) = &mut self.draft {
                    d.launch_args = v;
                }
            }
            Message::GamescopeArgsChanged(v) => {
                if let Some(d) = &mut self.draft {
                    d.gamescope_args = v;
                }
            }
            // 调用方只递这一族;真走到这里,说明 `mod.rs` 那条 `m @ (...)` 漏了它。
            _ => return Task::none(),
        }
        self.schedule_auto_save()
    }
    /// 一笔保存的**回包**：推进书签、报一句话、必要时补发，最后把库读一遍。
    ///
    /// 从 `update/mod.rs` 搬进来（照这个文件头说的）：这一族"改一笔就存"的字段都在这里，
    /// 回包与它们是一件事 —— BUG-18 那条"过期就补发"就住在这个函数里。
    pub(super) fn profile_saved(
        &mut self,
        generation: u64,
        result: Result<(), String>,
    ) -> Task<Message> {
        let Some(attempt) = self.save_in_flight.take() else {
            // 一笔只回一次,理论上到不了这儿;真到了也别让界面永远停在"保存中"。
            self.saving = false;
            return Task::none();
        };
        self.saving = false;
        // 写的是哪一组由**那一笔自己**说了算（回包里不带，见 `Message`）。
        let scope = attempt.scope;
        // 用户可能已经翻到别的游戏去了:回包只能落在它自己那一份草稿上,
        // 否则会把别人的 `*_original` 写成这个游戏的值。
        let same_game = self.selected.as_deref() == Some(attempt.draft.game_id.as_str());

        // 失败那条要挂 `set_error` 的 3 秒定时器，它是个 Task，得一路带回返回值。
        let mut error_task = Task::none();
        match &result {
            Ok(()) => {
                if same_game {
                    if let Some(draft) = self.draft.as_mut() {
                        // 服务端现在有的就是这一笔带过去的东西 ⇒ 把**这一组**
                        // 的书签推进过去,下一次只发改过的字段(游戏盘没挂载时
                        // 也不会因为重发旧路径而白报错)。另外两组没动过,别碰。
                        match scope {
                            SaveScope::Auto => {
                                self.refresh.auto_baseline = Some(attempt.draft.clone());
                                draft.launch_args_original = attempt.draft.launch_args.clone();
                                draft.direct_launch_original = attempt.draft.direct_launch;
                                draft.auto_watch_original = attempt.draft.auto_watch;
                                draft.process_name_original = attempt.draft.process_name.clone();
                            }
                            SaveScope::Paths => {
                                draft.root_save_editor.invalidate_location();
                                draft.game_dir_original = attempt.draft.game_dir.clone();
                                draft.exe_original = attempt.draft.exe.clone();
                                draft.game_dir_mount_original =
                                    attempt.draft.game_dir_mount.clone();
                                draft.exe_mount_original = attempt.draft.exe_mount.clone();
                            }
                            SaveScope::Saves => {
                                draft.save_paths_original = attempt.draft.save_paths.clone();
                            }
                            SaveScope::Launch => {
                                draft.launch_setup_original = attempt.draft.launch_setup.clone();
                                self.launch_save_message =
                                    Some(FormMsg::ok("已保存，下次启动时生效。"));
                            }
                        }
                    }
                    self.report_saved(
                        if scope == SaveScope::Auto {
                            "已自动保存"
                        } else {
                            "已保存"
                        },
                        true,
                    );
                }
            }
            Err(e) => {
                // 草稿一个字都不动:用户正在打的那半截不能被回包吃掉。
                //
                // ⚠ **失败一律挂到顶部的错误条上**(用户 2026-09-27 报"点保存什么反馈都没有"):
                // 底部动作区那行小字离触发它的那颗按钮隔着一整页(「保存路径」在页面中部,
                // 那行字在整页最底部),而像"游戏目录不存在: /mnt/f1/…"这种拒绝只在那儿
                // 出现一次 —— 页面上等于没有提示。同一款上仍然在底部留一句,两处都看得见。
                error_task = self.set_error(format!("保存失败: {e}"));
                if same_game {
                    self.report_saved(format!("保存失败: {e}"), false);
                    if scope == SaveScope::Launch {
                        self.launch_save_message = Some(FormMsg::error(format!("保存失败：{e}")));
                    }
                }
            }
        }

        // 先看有没有**排队**的那一笔（SC-02）：它是用户真正想做的那一次，手里带着
        // 被挡下时的那份草稿（可能属于刚切走的那一款）。它比"拿当前草稿再存一遍"
        // 精确得多 —— 后者在换款之后拿到的是**别人的**草稿。
        if let Some(pending) = self.pending_save.take() {
            return Task::batch([error_task, self.dispatch_save(pending)]);
        }

        // 这一笔已经过期(按过「重置」、又改过,或者用户已经翻到别的游戏去了):
        // 配置里现在写着的可能是一个用户不要的值,用手上的草稿再存一次把它拉
        // 回来。⚠ **不能只看 `same_game`**:切到另一款之后,新款那笔编辑会因为
        // "上一笔还在路上"被退回,这里若不补发就再也没人发它了 —— B 的修改就是
        // 这样丢的(BUG-18)。
        //
        // ⚠ **只有自动那一族才补发**:路径与存档位置是按钮驱动的,补发等于又把它
        // 变回自动保存(用户 2026-09-25 明确不要那个)。
        if scope == SaveScope::Auto && generation != self.autosave_generation {
            return Task::batch([error_task, self.begin_auto_save()]);
        }
        // 存完把库读一遍:列表与"已存值"要跟上,否则退出这一页再进来看到的是旧的。
        // 页面自己的副本不会被它重置(种子没动,见 game-settings.slint)。
        Task::batch([error_task, self.read_library(true)])
    }

    /// 「重置」：作废挂在防抖窗口里的那一笔，再按「已存值」把页面铺一遍。
    pub(super) fn reset_profile(&mut self) -> Task<Message> {
        // 作废还挂在防抖窗口里的那一笔,然后把页面重新按「已存值」铺一遍
        // (真正把副本抄回去的是 wire 里的 `reseed_detail`)。
        self.cancel_auto_save();
        // 排队中的那笔也作废：用户刚说了"还原成已保存的设置"，没有人还想要它。
        self.pending_save = None;
        self.launch_save_message = None;
        let Some(game) = self.selected_game().cloned() else {
            return Task::none();
        };
        let unchanged = self
            .draft
            .as_ref()
            .is_none_or(|draft| draft.matches_stored(&game));
        self.draft = Some(Draft::from_game(&game));
        self.refresh.auto_baseline = self.draft.clone();
        self.report_saved(
            if unchanged {
                "没有未保存的改动"
            } else {
                "已还原为已保存的设置"
            },
            true,
        );
        Task::none()
    }
}
