//! 「云端存档」这一页的消息：读索引、深度扫描、搜索、点开看版本。
//!
//! 从 `update/sync.rs` 拆出来：那边的设置与凭据本身就是一整块，而这一块**只跟云端打交道**、
//! 一个字都不改本机配置 —— 语义上就该分开。
//!
//! ⚠ 这一页对云端是**能删的**（用户 2026-09-26 定了分工：这里是"管理云端的工具"，平等处理
//! 云端所有游戏，不关心本机有没有装上它）：清单里点开某一款 → 看它每一版 → 每一版再点进去
//! 就是一个存档的管理页（现在只有删除）。"本机 ↔ 云端"的交互（上传 / 取回 / 覆盖本机）不在
//! 这里，在单游戏设置那页（`update/versions.rs`）。
//!
//! 两条读路径的代价差得很远，所以分成两颗按钮：
//!   * 「刷新」读**索引**（一次读，便宜）；
//!   * 「深度扫描云端」读**所有身份卡**并重建索引（kopia 那边一张卡一次 `restore`，慢）。

use super::super::*;

impl App {
    pub(super) fn apply_cached_cloud(&mut self, reply: CloudListReply) {
        self.cloud.msg = Some(if reply.cached_at.is_empty() {
            "当前目标暂无本机云端清单。点「刷新」从云端读取。".into()
        } else {
            cloud_summary(&reply)
        });
        self.cloud.ok = true;
        self.cloud.indexed = reply.indexed;
        self.cloud.rows = reply.rows;
        if self.cloud.open.is_some() && self.cloud.opened().is_none() {
            self.cloud.back();
            self.cloud_version.closed();
        }
    }

    /// 切到「云端存档」时该做什么：每一趟都问一次 daemon 的**本机缓存**。
    ///
    /// 走 `sync.cloud_cache` 而不是 `sync.cloud_list(refresh = false)`：后者在缓存缺失或
    /// 过期时会顺手联网刷新（可能拉起 rclone），而「进页面」不该是这个动作。过期也照读缓存，
    /// 要新内容由用户按「刷新」或「深度扫描云端」。
    ///
    /// `cache_generation` 是这一趟的标记：切页、重复进入、之后的刷新/删除/深扫都会让更早
    /// 发出的缓存回包作废，不能盖掉更新近的结果。
    pub(super) fn cloud_entered(&mut self) -> Task<Message> {
        self.cloud.cache_generation = self.cloud.cache_generation.wrapping_add(1);
        let generation = self.cloud.cache_generation;
        self.cloud.cache_loading = true;
        self.cloud.msg = Some("正在读本机那份云端清单…".to_string());
        let socket = self.daemon_socket.clone();
        self.activity(
            "拉取云端清单",
            async move {
                crate::rpc::call(&socket, "sync.cloud_cache", None)
                    .await
                    .and_then(|value| parse_cloud_list(&value))
            },
            move |result| Message::CloudCacheLoaded(generation, result),
        )
    }

    /// update_cloud 负责的那一批消息（路由见 `update/mod.rs`）。
    pub(super) fn update_cloud(&mut self, message: Message) -> Task<Message> {
        match message {
            // 这一颗是**唯一**会强制联网的读（用户 2026-09-23："除了云端存档标签页的刷新
            // 以外其他地方都不会触发刷新缓存"）。
            Message::CloudRefresh => {
                self.cloud.loading = true;
                self.cloud.msg = Some("正在从云端读索引…".to_string());
                self.cloud.ok = true;
                let socket = self.daemon_socket.clone();
                self.activity(
                    "刷新云端清单",
                    async move { cloud_list(&socket, true).await },
                    Message::CloudLoaded,
                )
            }
            Message::CloudLoaded(result) => {
                // 刷新已经给出结果：在它之前发出去的缓存读取都不该再回来盖它。
                self.cloud.cache_generation = self.cloud.cache_generation.wrapping_add(1);
                self.cloud.cache_loading = false;
                self.cloud.loading = false;
                self.cloud.scanning = false;
                match result {
                    Ok(reply) => {
                        self.cloud.msg = Some(cloud_summary(&reply));
                        self.cloud.ok = true;
                        self.cloud.loaded(reply);
                        // 清单整份换过了：两层详情都可能已经不成立。
                        self.cloud_version.closed();
                    }
                    Err(e) => {
                        self.cloud.ok = false;
                        self.cloud.msg = Some(format!("读云端清单失败: {e}"));
                    }
                }
                Task::none()
            }
            Message::CloudCacheLoaded(generation, result) => {
                // 这一趟已经过期（切页、重复进入、之后的刷新/删除/深扫）：不要拿旧缓存盖新结果。
                if generation != self.cloud.cache_generation {
                    return Task::none();
                }
                self.cloud.cache_loading = false;
                // 缓存只负责「回到这一页时显示上次看到的清单」；不在这一页就不铺。
                if self.tab != Tab::Cloud {
                    return Task::none();
                }
                // 主动刷新 / 深扫 / 删除在途时，让它们的结果优先，这一趟缓存先不应用。
                if self.cloud.loading
                    || self.cloud.scanning
                    || self.cloud.busy
                    || self.cloud_version.busy
                {
                    return Task::none();
                }
                match result {
                    Ok(reply) => self.apply_cached_cloud(reply),
                    Err(e) => {
                        self.cloud.ok = false;
                        self.cloud.msg = Some(format!("读本机云端清单失败: {e}"));
                    }
                }
                Task::none()
            }
            Message::CloudScan => {
                self.cloud.scanning = true;
                self.cloud.msg =
                    Some("正在深度扫描云端（要读每一张身份卡，可能会慢）…".to_string());
                self.cloud.ok = true;
                let socket = self.daemon_socket.clone();
                self.activity(
                    "深度扫描云端",
                    async move { cloud_scan(&socket).await },
                    Message::CloudScanned,
                )
            }
            Message::CloudScanned(result) => {
                // 深扫的清单比任何更早发出的缓存读取都新。
                self.cloud.cache_generation = self.cloud.cache_generation.wrapping_add(1);
                self.cloud.cache_loading = false;
                self.cloud.scanning = false;
                match result {
                    Ok(reply) => {
                        let count = reply.rows.len();
                        let source = reply.source_label();
                        let trouble = reply.trouble_label();
                        self.cloud.ok = true;
                        self.cloud.loaded(reply);
                        self.cloud_version.closed();
                        // 深度扫描还会顺手把指纹唯一命中的绑上（`sync.pairing` 干的），
                        // 所以这句话里要提一句"配对了没有"。
                        let mut message = match self.cloud.matched() {
                            0 => format!("扫描完成：云端 {count} 款，没有新配上的。"),
                            bound => {
                                format!("扫描完成：云端 {count} 款，其中 {bound} 款已配上本机。")
                            }
                        };
                        message.push_str(&format!("\n{source}"));
                        if let Some(trouble) = trouble {
                            message.push_str(&format!("\n{trouble}"));
                        }
                        self.cloud.msg = Some(message);
                    }
                    Err(e) => {
                        self.cloud.ok = false;
                        self.cloud.msg = Some(format!("深度扫描失败: {e}"));
                    }
                }
                Task::none()
            }
            Message::CloudSearch(text) => {
                // 本地过滤：不打网络，也不动已经读到的清单。
                self.cloud.search = text;
                Task::none()
            }
            Message::CloudOpenGame(key) => {
                // 值不值得问云端由模型判（重复点同一款不再问），有单测。
                if !self.cloud.open(&key) {
                    return Task::none();
                }
                // 换一款就把再下一层那个"某一个存档"的页面收掉（它属于上一款）。
                self.cloud_version.closed();
                let socket = self.daemon_socket.clone();
                let asked = key.clone();
                self.activity(
                    "读这一款的版本列表",
                    async move { cloud_versions(&socket, asked).await },
                    move |result| Message::CloudVersionsLoaded(key, result),
                )
            }
            Message::CloudVersionsLoaded(key, result) => {
                match result {
                    Ok(versions) => self.cloud.versions_loaded(&key, versions),
                    // 挂在哪一款上由模型判（点开甲又点开乙时，甲的回包要丢掉）。
                    Err(e) => self
                        .cloud
                        .versions_failed(&key, format!("列《{key}》的版本失败: {e}")),
                }
                Task::none()
            }
            Message::CloudBack => {
                self.cloud.back();
                self.cloud_version.closed();
                Task::none()
            }
            // ── 这一款详情页底部那两颗"整款"按钮（纯云上的管理，不碰本机） ──
            Message::CloudDeleteVersions => {
                self.cloud.delete_requested(Confirmation::ClearVersions);
                Task::none()
            }
            Message::CloudDeleteIdentity => {
                self.cloud.delete_requested(Confirmation::ForgetIdentity);
                Task::none()
            }
            Message::CloudDeleteCancelled => {
                self.cloud.cancelled();
                Task::none()
            }
            Message::CloudDeleteConfirmed => {
                let Some(action) = self.cloud.confirmed() else {
                    return Task::none();
                };
                // 两颗按钮都按**点开的那一款**动手；列表上按不到它们（弹窗只在详情里）。
                let Some(key) = self.cloud.open.clone() else {
                    return Task::none();
                };
                let socket = self.daemon_socket.clone();
                match action {
                    Confirmation::ClearVersions => self.activity(
                        "删除云端版本",
                        async move { sync_clear_versions(&socket, key).await },
                        Message::CloudDeleted,
                    ),
                    Confirmation::ForgetIdentity => self.activity(
                        "忘掉这条云端身份",
                        async move { sync_forget_identity(&socket, key).await },
                        Message::CloudDeleted,
                    ),
                    // 别的动作不会从这一页发出来（`delete_requested` 只接受这两个）。
                    _ => unreachable!("这一页只发得出那两颗\"整款\"删除"),
                }
            }
            Message::CloudDeleted(result) => {
                self.cloud.deleted(result);
                // 删除结果比更早发出的缓存读取新：作废那些回包。
                self.cloud.cache_generation = self.cloud.cache_generation.wrapping_add(1);
                self.cloud.cache_loading = false;
                Task::none()
            }
            // ── 再下一层：一个存档的管理页（现在只有删除） ──
            Message::CloudVersionOpened(version) => {
                // 那一版得在手上这份列表里（页面上的每一个条目都来自它）；找不到就当没点。
                let Some(row) = self
                    .cloud
                    .versions
                    .iter()
                    .find(|row| row.name == version)
                    .cloned()
                else {
                    return Task::none();
                };
                let (Some(game_name), Some(key)) = (
                    self.cloud.opened().map(|row| row.name.clone()),
                    self.cloud.open.clone(),
                ) else {
                    return Task::none();
                };
                self.cloud_version.opened(&game_name, &key, &row);
                Task::none()
            }
            Message::CloudVersionClosed => {
                self.cloud_version.closed();
                Task::none()
            }
            Message::CloudVersionDeleteRequested => {
                self.cloud_version.requested();
                Task::none()
            }
            Message::CloudVersionCancelled => {
                self.cloud_version.cancelled();
                Task::none()
            }
            Message::CloudVersionConfirmed => {
                let Some((key, version)) = self.cloud_version.confirmed() else {
                    return Task::none();
                };
                let socket = self.daemon_socket.clone();
                self.activity(
                    "删除那一版存档",
                    async move { sync_delete_version(&socket, key, version).await },
                    Message::CloudVersionDeleted,
                )
            }
            Message::CloudVersionDeleted(result) => {
                // 成了：那一页自己收掉，结果写在外层那一页上（用户被送回去时看得见）。
                if let Some((version, summary)) = self.cloud_version.deleted(result) {
                    self.cloud.forget_version(&version, summary);
                }
                // 删除结果比更早发出的缓存读取新：作废那些回包。
                self.cloud.cache_generation = self.cloud.cache_generation.wrapping_add(1);
                self.cloud.cache_loading = false;
                Task::none()
            }
            // 委派是按变体名精确列的：漏一个就会走到这里，测试会立刻炸。
            other => unreachable!("update_cloud 收到了不该由它处理的消息: {other:?}"),
        }
    }
}

/// 清单读完那句话说三件事：索引建过没有、有几款、**这份清单是什么时候拿到的**。
///
/// 最后那件是用户 2026-09-23 要的：索引平时读的是本机缓存，不写清时间用户会以为"云端就
/// 长这样"，而它可能已经旧了一小时。后台刷新失败的原因也在同一句里说（免得用户只看到一份
/// 旧清单而不知道原因）。
fn cloud_summary(reply: &CloudListReply) -> String {
    let mut message = match (reply.indexed, reply.rows.len()) {
        (false, _) => "桶里还没有这份索引。点「深度扫描云端」扫一次，之后刷新就快了。".to_string(),
        (true, 0) => "云端还没有游戏。".to_string(),
        (true, count) => format!("云端 {count} 款游戏。点一款看它每一版。"),
    };
    let source = reply.source_label();
    if !source.is_empty() {
        message.push_str(&format!("\n{source}"));
    }
    if let Some(trouble) = reply.trouble_label() {
        message.push_str(&format!("\n{trouble}"));
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(name: &str, from_cache: bool) -> CloudListReply {
        CloudListReply {
            indexed: true,
            from_cache,
            cached_at: "2026-09-23T10:15:00Z".into(),
            rows: vec![CloudGameRow {
                cloud_key: format!("key-{name}"),
                name: name.into(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn entering_cloud_asks_for_the_daemon_cache_every_time() {
        let (mut app, _) = App::new();

        let before = app.cloud.cache_generation;
        assert_eq!(app.cloud_entered().into_effects().len(), 1);
        assert_eq!(app.cloud.cache_generation, before + 1);
        assert!(app.cloud.cache_loading);

        let entered = app.cloud.cache_generation;
        assert_eq!(app.cloud_entered().into_effects().len(), 1);
        assert_eq!(app.cloud.cache_generation, entered + 1);
    }

    #[test]
    fn a_cache_reply_only_applies_on_the_cloud_page() {
        let (mut app, _) = App::new();
        let generation = app.cloud.cache_generation;
        app.cloud.cache_loading = true;

        app.tab = Tab::Games;
        let _ = app.update(Message::CloudCacheLoaded(
            generation,
            Ok(reply("cached", true)),
        ));
        assert!(app.cloud.rows.is_empty());
        assert!(!app.cloud.cache_loading);

        app.tab = Tab::Cloud;
        app.cloud.cache_loading = true;
        let _ = app.update(Message::CloudCacheLoaded(
            generation,
            Ok(reply("cached", true)),
        ));
        assert_eq!(app.cloud.rows[0].name, "cached");
    }

    #[test]
    fn a_cache_reply_cannot_override_a_refresh_scan_or_delete_in_flight() {
        let (mut app, _) = App::new();
        app.tab = Tab::Cloud;

        let generation = app.cloud.cache_generation;
        let _ = app.update(Message::CloudRefresh);
        app.cloud.cache_loading = true;
        let _ = app.update(Message::CloudCacheLoaded(
            generation,
            Ok(reply("stale", true)),
        ));
        assert!(app.cloud.rows.is_empty(), "刷新在途时缓存回包不应用");
        assert!(app.cloud.loading, "缓存回包不能复位刷新的 loading");
        assert!(!app.cloud.cache_loading, "缓存自己的 loading 要收掉");

        let _ = app.update(Message::CloudLoaded(Ok(reply("fresh", false))));
        assert_eq!(app.cloud.rows[0].name, "fresh");
        let _ = app.update(Message::CloudCacheLoaded(
            generation,
            Ok(reply("stale", true)),
        ));
        assert_eq!(app.cloud.rows[0].name, "fresh", "刷新完成后旧缓存回包作废");

        let generation = app.cloud.cache_generation;
        let _ = app.update(Message::CloudScan);
        app.cloud.cache_loading = true;
        let _ = app.update(Message::CloudCacheLoaded(
            generation,
            Ok(reply("stale", true)),
        ));
        assert_eq!(app.cloud.rows[0].name, "fresh", "深扫在途时缓存回包不应用");
        assert!(app.cloud.scanning, "缓存回包不能复位深扫的 scanning");

        let _ = app.update(Message::CloudScanned(Ok(reply("scanned", false))));
        assert_eq!(app.cloud.rows[0].name, "scanned");
        let _ = app.update(Message::CloudCacheLoaded(
            generation,
            Ok(reply("stale", true)),
        ));
        assert_eq!(
            app.cloud.rows[0].name, "scanned",
            "深扫完成后旧缓存回包作废"
        );

        let generation = app.cloud.cache_generation;
        app.cloud.busy = true;
        app.cloud.cache_loading = true;
        let _ = app.update(Message::CloudCacheLoaded(
            generation,
            Ok(reply("stale", true)),
        ));
        assert!(app.cloud.busy, "缓存回包不能复位删除的 busy");
        assert!(!app.cloud.cache_loading);
        assert_eq!(app.cloud.rows[0].name, "scanned");
    }
}
