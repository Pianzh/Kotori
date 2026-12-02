//! The Elm-style message enum and the small enums it carries.

#[cfg(feature = "debug-panels")]
use super::debug::DebugPanel;
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Games,
    Add,
    /// 「云端存档」：云端有哪些游戏、点开看每一版（只读云端）。
    Cloud,
    /// 云同步独占一页(旧 UI 把它塞在「设置」里,Win11 的导航更适合分开)。
    ///
    /// ⚠ 用户 2026-09-23 定了：这一页最后要**整页搬进「设置」**（导航只剩
    /// 游戏库 / 添加 / 云端存档 / 设置），那一步与配对表的合并一起做。
    Sync,
    Settings,
}

/// 冲突弹窗（§6.8 B）那三颗按钮的三个后果。
///
/// 三个都要真的接上（§6.9 要求三个按钮都在且都由测试钉住），而且**都不阻塞游戏启动**。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictAction {
    /// ① 用云端覆盖本机：立刻走 §6.5 那条路（先看再覆盖）。**这一颗不启动游戏** ——
    /// 它是"先把存档弄对"，用户随后自己按「启动」。
    UseCloud,
    /// ② 保留本机（结束后上传）：什么都不拉，只把"本次允许上传"的牌子立起来。
    KeepLocal,
    /// ③ 稍后再说：本次**不拉也不传**，游戏照常启动（闸门 b 不满足）。
    Later,
}

/// Which sync input a keystroke went to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SyncField {
    Endpoint,
    Bucket,
    Prefix,
    KeepVersions,
    KeyId,
    AppKey,
    /// 两个引擎的可执行文件在哪（云同步页的「程序位置」）。
    RcloneBinary,
    KopiaBinary,
}

/// 「浏览…」要往哪个输入框里填。
///
/// 一个枚举而不是"页面上第几个框":回调是各页各自声明的(`wire.rs` 里一对一映射),
/// 所以这里多一点名字换来的是"改一个页面不会串到另一个页面"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathTarget {
    /// 添加游戏页的两个框。
    NewGameDir,
    NewExe,
    /// 单个游戏设置页:路径那一组的两个框。
    GameDir,
    Exe,
    /// 单个游戏设置页:第几行存档位置。
    SavePath(usize),
    /// 设置页:wine prefix。
    WinePrefix,
    WineRuntime(u64),
    WineRuntimePrefix(u64),
    CustomLauncher(u64),
    /// 云同步页:两个引擎的可执行文件位置(「程序位置」那一组)。
    RcloneBinary,
    KopiaBinary,
}

#[derive(Debug, Clone)]
pub enum Message {
    TabChanged(Tab),
    LibraryRead(u64, Result<Vec<UiGame>, String>),
    DaemonStartupRequested,
    DaemonStartupFinished(Result<daemon_startup::StartupOutcome, String>),
    GamesLoaded(Result<Vec<UiGame>, String>),
    /// 那一颗「启动 / 停止」按钮(同一颗按钮两种时候):该启动还是该停,由 Rust 看
    /// 会话表决定(见 `App::run_action`)—— 文案与动作出自同一个判断。
    ToggleRun(String),
    /// 「停止」的二次确认里用户按了取消(那颗按钮会真的把游戏结束掉,所以问一次)。
    StopCancelled,
    LaunchDone(Result<Value, String>),
    /// 启动前那一问的回答：`ok`（没问题）/ `pair`（新建一条身份）/ `off`（关掉这一款的
    /// 同步）。三个回答之后都会照常启动，见 `widgets/sync-ask.slint`。
    SyncAskAnswered(String),
    /// 「改配对…」：收起那一问、打开云端清单，从云端已有的一条里挑（见 `model::cloud_pick`）。
    SyncAskPairRequested,
    /// 启动那一问里那颗「就绑这一条」：直接绑上弹窗里显示的那一条，然后启动。
    SyncAskBindFound,
    /// 单游戏页那颗「参与云同步」开关（`sync_enabled`，用户 2026-09-24 要的界面入口）。
    SyncParticipatingToggled(bool),
    SyncParticipatingSaved(bool, Result<(), String>),
    /// 单游戏页「更改绑定…」：打开云端清单，挑中的那条成为新的绑定（不启动游戏）。
    SyncRebindRequested,
    /// 新建一条云端身份的最后一步确认（入口是绑定清单里置顶的那一条）。
    SyncNewIdentityConfirmed,
    SyncNewIdentityCancelled,
    /// 「更改绑定…」那个浮层底部那颗「新建一条云端身份」：收起浮层、进入确认。
    CloudPickNewIdentity,
    /// 换绑 / 新建的结果（成败都在这一页上说一句）。
    SyncBindingChanged(Result<(), String>),
    GameSelected(String),
    BackToList,
    SearchChanged(String),
    AlgoChanged(String),
    SharpnessChanged(f32),
    InternalWChanged(String),
    InternalHChanged(String),
    OutputWChanged(String),
    OutputHChanged(String),
    ScaleRatioChanged(String),
    DirectLaunchToggled(bool),
    AutoWatchToggled(bool),
    /// 详情页「跟随的进程」那一栏(存进配置的进程名)。
    ProcessNameChanged(String),
    /// 打开「从运行中的进程里挑」浮层(添加游戏页那个入口:挑一个正在跑的进程,
    /// 把它变成一条新档案)。
    ProcessPickerOpen,
    /// 候选到了(打开时那一次 `process.list`)。
    ProcessesLoaded(Result<Vec<ProcessRow>, String>),
    ProcessQueryChanged(String),
    /// 挑了**过滤后**那一份里的第 index 行。
    ProcessPicked(usize),
    ProcessPickerClose,
    FullscreenToggled(bool),
    FramerateChanged(String),
    ExePathChanged(String),
    /// exe 的额外参数。页面上是一行文本,存的时候按空白切成 argv
    /// (见 `parse::scale::split_args`)。
    LaunchArgsChanged(String),
    /// 手写的 gamescope 参数(切分规则同上)。它非空时档案里其它缩放设置**全部
    /// 让位**,运行时缩放也一并停用,见 `ScaleProfile::gamescope_args`。
    GamescopeArgsChanged(String),
    GameDirChanged(String),
    /// 挂载引用那两栏（盘号 / 磁盘内相对目录）在编辑页被改动。
    GameDirDiskChanged(String),
    GameDirRelativeChanged(String),
    ExeDiskChanged(String),
    ExeRelativeChanged(String),
    /// 挑完一条路径之后，daemon 认出它落在哪块盘上 —— 把编辑页草稿里对应那两栏
    /// 填好（第一个参数：是不是 exe 那一栏）。盘认不出来就是 `None`，什么都不动。
    MountInferred(bool, Result<Option<MountRef>, String>),
    SavePathKindChanged(usize, String),
    SavePathChanged(usize, String),
    SavePathExcludeChanged(usize, String),
    AddSavePath,
    RemoveSavePath(usize),
    RootSave(crate::ui::root_saves::RootSaveEvent),
    /// 改一下就自动存一次:这是防抖定时器到点。
    ///
    /// 带着世代号 —— 定时器醒来时它已经过期(用户还在改)就什么都不做,见
    /// `App::schedule_auto_save`。它只写"自动那一族"(缩放、启动方式、自动追踪、
    /// 额外参数),**不含路径与存档位置**。
    AutoSave(u64),
    /// 按了「路径」或者「存档位置」那一组下面的保存按钮。
    ///
    /// 用户 2026-09-25 改的主意:这两组改一半就自动写下去会误伤(daemon 会拒、界面
    /// 弹错,真写错一次就把这一款指到别处了),所以只有这一条能把它们落盘。
    SaveGroup(SaveScope),
    /// 一次保存的回包。世代号对不上说明这一笔已经过期(用户按过「重置」或又改了),
    /// 那时得拿手上的草稿再存一次,否则配置里留着的是一个用户已经不要的值。
    /// **写的是哪一组问 `App::save_in_flight`**(那一笔自己记着),回包里不用再带。
    ProfileSaved(u64, Result<(), String>),
    /// `App::set_error` 挂的那个"3 秒到了"的定时器：世代号对得上才清。
    ClearError(u64),
    /// 一件耗时的事跑完了：把底部那行"正在…"摘掉、记下"刚做完什么"（带耗时），然后照常
    /// 处理它自己的回包（`Box<Message>`，见 `App::activity`）。
    ///
    /// 那个世代号与 `ClearError` 同一个道理：迟到的收尾**不许**把后来那件事的状态清掉
    /// —— 用户连着点两下时，"上一件跑完了"不能把"下一件正在跑"抹成空闲。
    ActivityFinished(u64, String, Box<Message>),
    /// 一个后台任务 panic 了（见 `driver::spawn`）。
    ///
    /// 回包丢失，复位等待它的界面状态。
    EffectPanicked,
    /// 「重置」:回到已保存的设置(没有保存按钮之后,这是填错值的唯一退路)。
    ResetProfile,
    DeleteRequested,
    DeleteCancelled,
    DeleteConfirmed,
    Deleted(Result<(), String>),
    NewNameChanged(String),
    NewGameDirChanged(String),
    NewExeChanged(String),
    /// 添加页那两栏挂载引用（盘号 / 磁盘内相对目录）。
    NewGameDirDiskChanged(String),
    NewGameDirRelativeChanged(String),
    NewExeDiskChanged(String),
    NewExeRelativeChanged(String),
    /// 挑完 exe / 根目录之后 daemon 认出它在哪块盘上 —— 把添加页那两栏自动填好
    /// （用户 2026-09-25 定的"中间加一小步"）。第一个参数：是不是 exe 那一栏。
    NewMountInferred(bool, Result<Option<MountRef>, String>),
    CreateRequested,
    CreateFinished(Result<(String, Option<String>), String>),
    /// 添加页的云端匹配:防抖到点(`MatchExeReady` 带回当时那个 exe,已经不是当前值就丢掉)、
    /// 回包、挑一条、「不是这一款」、改主意(见 `model::add`)。
    MatchExeReady(String),
    /// 回包里带着三个事实（建过索引没有 / 这次刷新成不成 / 命中的几行），见 `MatchReply` ——
    /// "索引是旧的"与"云端没有这一款"必须分得开。
    MatchLoaded(String, Result<MatchReply, String>),
    MatchChoose(String),
    MatchDecline,
    MatchUndoDecline,
    /// 「自己选…」那个浮层:打开(顺带读一次云端清单)、回包、搜索、挑一条、收起、
    /// 以及「改回自动」(见 `model::cloud_pick`)。
    ///
    /// 打开时带上**用途**：添加页挑中的是"这一款就绑它"，启动前那一问挑中的是
    /// "这一次就用它启动" —— 同一个选择器，落点不同。
    CloudPickOpen(CloudPickPurpose),
    CloudPickLoaded(Result<CloudListReply, String>),
    CloudPickSearch(String),
    CloudPickChoose(String),
    CloudPickDismiss,
    MatchClearPick,
    /// 添加之后顺手认领云端那一条的结果(`sync.pair`)。失败**不算添加失败**。
    GamePaired(Result<(), String>),
    WinePrefixChanged(String),
    SaveWinePrefix,
    ClearWinePrefix,
    WinePrefixSaved(Result<(), String>),
    WineRuntimeEdit(WineRuntimeEdit),
    GameLaunchEdit(GameLaunchEdit),
    GamescopePathChanged(String),
    SetGamescopePath(bool),
    GamescopePathLoaded(Result<Option<String>, String>),
    GamescopePathSaved(String, Result<Option<String>, String>),
    WineStatusLoaded(Result<WineStatus, String>),

    // ── 「浏览…」:借系统自己的对话框挑一个位置 ──────────────────────────────
    /// 这台机器上有没有可用的对话框(没有就给出理由)。开机问一次。
    PickerProbed(Result<(), String>),
    /// 用户点了「浏览…」。
    PickPath(PathTarget),
    /// 对话框回来了:`Ok(None)` 是用户取消,`Err` 是它根本打不开。
    PathPicked(PathTarget, Result<Option<std::path::PathBuf>, String>),
    /// 设置页的「后台服务」:手动把守护进程拉起来 / 停掉(以前只能敲命令行)。
    ServiceStart,
    ServiceStop,
    ServiceStopped(Result<String, String>),
    StatusLoaded(Result<DaemonStatus, String>),
    /// 设置页:把配置切到便携 / 默认地点(`true` = 便携)。
    ConfigSourcePicked(bool),
    ConfigSourceSwitched(Result<String, String>),
    /// 设置页「环境检查」的结果(`env.report`),以及用户按下的「重新检查」。
    EnvironmentLoaded(u64, Result<Environment, String>),
    EnvironmentReload,
    GraphicsReload,
    GraphicsGpu(String),
    GraphicsOverrides(String, String),
    GraphicsLoaded(u64, Result<Box<GraphicsSnapshot>, String>),
    StopDone(Result<(), String>),

    // --- cloud sync (settings tab) ---
    /// Box 起来的：`SyncStatus` 是这里最大的一份状态（三个引擎相关的字符串加上
    /// 游戏列表），直接塞进枚举会把每一个 `Message` 都撑到几百字节 —— 而消息在
    /// 每条事件上都要移动一次。
    SyncStatusLoaded(Box<Result<SyncStatus, String>>),
    SyncStatusRead(u64, u64, Box<Result<SyncStatus, String>>),
    SyncToggleEnabled(bool),
    /// 总开关单独保存，不动普通设置草稿。
    SyncToggleEnabledSaved(Result<(), String>),
    BackgroundAutoSyncToggled(bool),
    BackgroundAutoSyncSaved(Result<bool, String>),
    BackgroundSyncRequested(Result<(), String>),
    DetailSyncLoaded(u64, String, Result<SyncGameRow, String>),
    SyncField(SyncField, String),
    /// 换引擎（`rclone` / `kopia`），单独保存。
    SyncEngineSelected(String),
    /// 引擎那一次提交的回包。`Ok(true)` = 这次**真的换掉了**引擎，界面要把
    /// daemon 那条警告说出来（换引擎之后另一个引擎传的版本读不出来，且不报错）。
    SyncEngineSaved(Result<bool, String>),
    /// kopia 仓库密码：它不是 `[sync]` 里的设置项，所以不走 [`SyncField`]。
    SyncKopiaPasswordChanged(String),
    SyncSaveKopiaPassword,
    /// `Ok(true)` = 清除成功，回到默认密码。
    SyncKopiaPasswordSaved(Result<bool, String>),
    SyncSaveSettings,
    SyncSettingsSaved(Result<(), String>),
    SyncSaveCredentials,
    SyncCredentialsSaved(Result<(), String>),
    SyncClearCredentials,
    SyncCredentialsCleared(Result<(), String>),
    SyncTest,
    SyncTested(Result<String, String>),
    /// 「云端存档」页：读**索引**列云端有哪些游戏（用户按刷新才走，一次读）。
    CloudRefresh,
    CloudLoaded(Result<CloudListReply, String>),
    /// 切到「云端存档」页时读**本机缓存**（`sync.cloud_cache`）的回包。
    ///
    /// `u64` 是发起这一读时的 `cache_generation`：切页 / 重复进入 / 之后又按了刷新、删除
    /// 或深扫，更早那一趟的回包就不能再盖掉更新近的结果。
    CloudCacheLoaded(u64, Result<CloudListReply, String>),
    /// 深度扫描：读**所有身份卡**、重建索引、顺手把能自动绑的绑上（慢，用户主动按）。
    CloudScan,
    CloudScanned(Result<CloudListReply, String>),
    /// 搜索框变了（本地过滤，不打网络）。
    CloudSearch(String),
    /// 点开某一款（整条可点）：参数是**云端落点**。
    CloudOpenGame(String),
    /// 返回列表。
    CloudBack,
    /// `(云端落点, 这一款的版本明细)`。
    CloudVersionsLoaded(String, Result<Vec<CloudVersionRow>, String>),
    /// 详情页底部那两颗"整款"按钮（纯云上的管理，不碰本机）：清空这一款的云端存档、
    /// 把这一款从云端抹掉（词条连存档）。两段式：先点、再确认。
    CloudDeleteVersions,
    CloudDeleteIdentity,
    CloudDeleteConfirmed,
    CloudDeleteCancelled,
    CloudDeleted(Result<String, String>),
    /// 云端存档页再下一层：**一个存档**的管理页（参数是这一版的名字）。
    CloudVersionOpened(String),
    CloudVersionClosed,
    CloudVersionDeleteRequested,
    CloudVersionConfirmed,
    CloudVersionCancelled,
    /// 删完了；成了就是 `Ok(一句话)`（那一版已经没了）。
    CloudVersionDeleted(Result<String, String>),
    /// 单游戏页那一页「这一款的云端存档」（`update::update_versions`）：点了身份那一条
    /// （整条可点）→ 开页，并按当前这一款去列它那条身份在云端的版本。
    GameVersionsOpened,
    GameVersionsClosed,
    GameVersionsLoaded(Result<Vec<CloudVersionRow>, String>),
    /// 某一行的「替换」：载荷是**版本名**，真正的动作等二次确认。
    GameVersionsReplaceVersion(String),
    /// 某一行的「删除」：同上，删的是云端这一版。
    GameVersionsDeleteVersion(String),
    /// 页尾那两颗"整款"按钮：清空这一款的云端存档 / 把这一款从云端抹掉（词条连存档）。
    GameVersionsClearVersions,
    GameVersionsForgetIdentity,
    /// 弹窗那两颗。四种动作共用同一个弹窗，所以确认/取消都不带载荷 —— 要办什么记在状态里。
    GameVersionsConfirmed,
    GameVersionsCancelled,
    GameVersionsReplaced(Result<String, String>),
    GameVersionsDeleted(Result<String, String>),
    SyncMasterPasswordChanged(String),
    SyncUnlock,
    SyncUnlocked(Result<(), String>),
    SyncSetMasterPassword,
    SyncMasterSaved(Result<FormMsg, String>),
    SyncStorageRequested(i32),
    SyncStorageCancelled,
    SyncStorageConfirmed,
    SyncStorageSaved(Result<FormMsg, String>),
    /// 锁上主密码凭据文件(密钥只留在内存里),以及删掉它(里面的凭据一起消失)。
    SyncLockCredentials,
    SyncCredentialsLocked(Result<(), String>),
    SyncMasterDeleteRequested,
    SyncMasterDeleteCancelled,
    SyncMasterDeleteConfirmed,
    SyncMasterDeleted(Result<Option<String>, String>),
    SyncNow(Option<String>),
    SyncNowDone(Result<FormMsg, String>),
    SyncRestoreRequested(String, Option<String>),
    SyncRestoreCancelled,
    SyncRestoreConfirmed,
    /// 横幅（§6.8 A）：进了某一页 ⇒ **异步**问一次"三方现在长什么样"。
    SyncSnapshotRequested(String),
    SyncSnapshotLoaded(Box<Result<SyncSnapshot, String>>),
    SyncSnapshotRead(u64, Box<Result<SyncSnapshot, String>>),
    /// 冲突弹窗（§6.8 B）那三颗按钮：用云端覆盖本机 / 保留本机（结束后上传）/ 稍后再说。
    SyncConflictResolve(ConflictAction),
    /// 「保留本机」那块牌子立好了（`sync.allow_upload` 的回话）。
    SyncConflictAllowed(Result<(), String>),
    /// 调试面板里按下了一颗按钮（**只有 `debug-panels` 构建里存在这个变体**）。
    ///
    /// 它的处理只做一件事：把假数据塞进既有的状态字段（见 `debug.rs`），让既有的 render
    /// 代码把那个弹窗/横幅画出来。⚠ 调试态下弹窗上的按钮一律**不走后端**（拦截在
    /// `update/mod.rs` 的入口）。
    #[cfg(feature = "debug-panels")]
    DebugActivate(DebugPanel),
}
