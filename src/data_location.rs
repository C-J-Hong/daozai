//! 数据目录的位置管理和迁移。
//!
//! 位置记录在 `%LOCALAPPDATA%\Daozai\data-location.json`。环境变量 `DAOZAI_DATA_DIR` 仍然优先，
//! 留给开发和测试。
//!
//! 迁移在启动时、确认没有其他岛仔实例之后执行。这个功能只做复制和写自己的说明文件，不删除、
//! 也不移动任何文件：把旧目录里的全部数据复制到新目录，逐项核对，核对通过才切换到新目录。
//! 旧目录里的数据原样保留，位置记下来显示在「关于」页，确认新目录正常后由用户自己删除。
//!
//! 每个数据目录里有一份说明文件 `data-dir.txt`，用来确认这个文件夹属于岛仔。数据迁走以后，
//! 旧目录里的说明文件改成记着「迁到了哪里」；位置记录丢失时靠它把自定义目录找回来，这样
//! 不会悄悄用旧目录里的旧数据启动。
//!
//! 目录链接（符号链接、目录联接）不进入也不复制：发现就停，一个文件都不复制。

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
#[cfg(any(test, windows))]
use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;

use serde::{Deserialize, Serialize};

/// 位置记录的文件名，在 `%LOCALAPPDATA%\Daozai` 里。
pub const STATE_FILE: &str = "data-location.json";
/// 数据目录里的说明文件，用来确认这个文件夹属于岛仔；数据迁走以后在里面记下迁到了哪里。
pub const MARKER_FILE: &str = "data-dir.txt";
const STATE_FORMAT: u32 = 1;
/// 最多记住几个留有旧数据的目录。
const PREVIOUS_LIMIT: usize = 4;
const MARKER: &str =
    "这个文件夹是岛仔的数据目录。\n这份说明文件由岛仔创建，用来确认文件夹属于岛仔，请勿删除或修改。\nformat=1\n";

#[cfg(windows)]
const SEPARATOR: char = '\\';
#[cfg(not(windows))]
const SEPARATOR: char = '/';

// ---------- 路径比较 ----------

/// 去掉 `\\?\` 前缀、解析 `..` 和 `.` 之后的路径，只用于比较和保存。
fn normalize(path: &Path) -> PathBuf {
    use std::path::Prefix;
    let mut out = PathBuf::new();
    let mut has_prefix = false;
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => {
                has_prefix = true;
                match prefix.kind() {
                    Prefix::VerbatimDisk(drive) | Prefix::Disk(drive) => {
                        out.push(format!("{}:{SEPARATOR}", drive as char));
                    }
                    Prefix::VerbatimUNC(server, share) | Prefix::UNC(server, share) => {
                        out.push(format!("{0}{0}", SEPARATOR));
                        out.push(server);
                        out.push(share);
                    }
                    Prefix::Verbatim(rest) | Prefix::DeviceNS(rest) => out.push(rest),
                }
            }
            Component::RootDir => {
                if !has_prefix {
                    out.push(SEPARATOR.to_string());
                }
            }
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => out.push(name),
        }
    }
    out
}

/// 比较路径用的文字：解析目录链接后的实际位置，Windows 下不区分大小写。
fn key(path: &Path) -> String {
    let plain = normalize(path);
    let real = fs::canonicalize(&plain).map(|real| normalize(&real)).unwrap_or(plain);
    let other = if SEPARATOR == '\\' { '/' } else { '\\' };
    let text = real.to_string_lossy().replace(other, &SEPARATOR.to_string());
    let text = text.trim_end_matches(SEPARATOR);
    if cfg!(windows) { text.to_lowercase() } else { text.to_owned() }
}

/// `path` 是否在 `dir` 里面（不含 `dir` 本身）。两者都是 `key` 的结果。
fn inside(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir).is_some_and(|rest| rest.starts_with(SEPARATOR))
}

fn same(a: &Path, b: &Path) -> bool {
    key(a) == key(b)
}

/// 磁盘根目录或网络共享的根。
fn is_root(path: &Path) -> bool {
    !normalize(path).components().any(|component| matches!(component, Component::Normal(_)))
}

/// 路径所在的位置：盘符，或者网络共享。
#[cfg(test)]
fn volume(path: &Path) -> String {
    key(path.ancestors().last().unwrap_or(path))
}

#[cfg(test)]
fn same_volume(a: &Path, b: &Path) -> bool {
    volume(a) == volume(b)
}

fn state_format() -> u32 {
    STATE_FORMAT
}

// ---------- 位置与记录 ----------

/// 迁移用到的固定位置。测试传入临时目录；正式运行时取自环境和程序位置。
#[derive(Clone, Debug)]
pub(crate) struct Layout {
    /// 没有自定义时使用的数据目录：`%APPDATA%\Daozai`。
    default_dir: PathBuf,
    /// 位置记录所在的目录：`%LOCALAPPDATA%\Daozai`。
    state_dir: PathBuf,
    /// 数据目录不能是这些位置，也不能包含它们；可以放在它们里面（默认目录就在 `%APPDATA%` 里）。
    reserved: Vec<PathBuf>,
    /// 数据目录不能是这些位置，也不能放在它们里面。
    system: Vec<PathBuf>,
    /// 岛仔程序所在目录。
    exe_dir: Option<PathBuf>,
}

impl Layout {
    /// 正式运行时的位置。读不到 `%LOCALAPPDATA` 时返回 `None`，这时不能更改数据目录。
    fn system() -> Option<Self> {
        let default_dir = crate::model::default_dir();
        let state_dir = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)?.join("Daozai");
        let existing = |names: &[&str]| -> Vec<PathBuf> {
            names.iter().filter_map(|name| std::env::var_os(name).map(PathBuf::from)).collect()
        };
        let mut reserved = existing(&["APPDATA", "LOCALAPPDATA", "USERPROFILE"]);
        reserved.push(state_dir.clone());
        Some(Self {
            default_dir,
            state_dir,
            reserved,
            system: existing(&[
                "WINDIR",
                "ProgramFiles",
                "ProgramFiles(x86)",
                "ProgramW6432",
                "ProgramData",
                "TEMP",
                "TMP",
            ]),
            exe_dir: std::env::current_exe().ok().and_then(|path| path.parent().map(PathBuf::from)),
        })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    /// 已选定目标，还没有动过任何文件。
    Plan,
    /// 目标里有本功能复制过去的内容；旧目录完整。
    Copy,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Moving {
    pub phase: Phase,
    pub to: PathBuf,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct State {
    #[serde(default = "state_format")]
    format: u32,
    /// 自定义数据目录；没有就是默认目录。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<PathBuf>,
    /// 还没完成的迁移。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moving: Option<Moving>,
    /// 迁移后旧数据留在了这些目录，最近的在前。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub previous: Vec<PathBuf>,
}

impl Default for State {
    fn default() -> Self {
        Self { format: STATE_FORMAT, dir: None, moving: None, previous: Vec::new() }
    }
}

impl State {
    /// 刚安装、还没有位置记录时的状态。
    fn new() -> Self {
        Self::default()
    }
}

/// 读位置记录。记录不在时，按默认目录里的说明找迁走的自定义目录。
fn load(layout: &Layout) -> Result<Option<State>, String> {
    let path = layout.state_dir.join(STATE_FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(recovered(layout)),
        Err(error) => return Err(format!("{}：{error}", path.display())),
    };
    let state = serde_json::from_slice::<State>(&bytes)
        .ok()
        .filter(|state| state.format == STATE_FORMAT)
        .ok_or_else(|| format!("{}：内容无法识别", path.display()))?;
    Ok(Some(State {
        dir: state.dir.filter(|dir| dir.is_absolute()),
        previous: state.previous.into_iter().filter(|dir| dir.is_absolute()).collect(),
        ..state
    }))
}

/// 位置记录不在了：默认目录里的说明记着数据迁到了哪里，按它找回来。
fn recovered(layout: &Layout) -> Option<State> {
    let target = moved_to(&layout.default_dir)?;
    // 说明指向的必须是一个还在的、属于岛仔的、自己没有再迁走的目录。
    if !target.is_absolute() || kind(&target) != Kind::Dir || !marker_valid(&target) || moved_to(&target).is_some()
    {
        return None;
    }
    Some(State { dir: Some(normalize(&target)), previous: vec![normalize(&layout.default_dir)], ..State::new() })
}

fn save(layout: &Layout, state: &State) -> io::Result<()> {
    fs::create_dir_all(&layout.state_dir)?;
    let mut body =
        serde_json::to_vec_pretty(state).map_err(|_| io::Error::other("位置记录无法编码"))?;
    body.push(b'\n');
    crate::model::atomic_write(&layout.state_dir.join(STATE_FILE), &body)
}

/// 决定数据目录在哪：环境变量 > 位置记录 > 默认目录。位置记录只在每个默认目录第一次用到时读一次。
pub(crate) struct Resolver {
    cache: Mutex<Option<(PathBuf, PathBuf)>>,
}

impl Resolver {
    pub(crate) const fn new() -> Self {
        Self { cache: Mutex::new(None) }
    }

    fn resolve(&self, default_dir: &Path) -> PathBuf {
        self.resolve_in(default_dir, Layout::system())
    }

    fn resolve_in(&self, default_dir: &Path, layout: Option<Layout>) -> PathBuf {
        let mut cache = self.cache.lock().unwrap_or_else(|error| error.into_inner());
        if let Some((base, dir)) = cache.as_ref() {
            if base == default_dir {
                return dir.clone();
            }
        }
        // 记录损坏时只能按默认目录启动；`startup` 会另外提示。
        let dir = layout
            .and_then(|layout| load(&layout).ok().flatten())
            .and_then(|state| state.dir)
            .unwrap_or_else(|| default_dir.to_owned());
        *cache = Some((default_dir.to_owned(), dir.clone()));
        dir
    }

    fn invalidate(&self) {
        *self.cache.lock().unwrap_or_else(|error| error.into_inner()) = None;
    }
}

static RESOLVER: Resolver = Resolver::new();

pub(crate) fn current(default_dir: &Path) -> PathBuf {
    RESOLVER.resolve(default_dir)
}

/// 位置记录变了之后调用，让下一次 `config_dir()` 重新读记录。
pub fn invalidate() {
    RESOLVER.invalidate();
}

static LAST_ERROR: Mutex<Option<String>> = Mutex::new(None);

/// 设置页显示用的当前状态。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Status {
    /// 当前使用的数据目录。
    pub dir: PathBuf,
    /// 没有自定义时使用的目录。
    pub default_dir: PathBuf,
    /// 环境变量 `DAOZAI_DATA_DIR` 生效时不能在这里更改。
    pub env_override: bool,
    /// 已安排但还没完成的迁移。
    pub moving: Option<Moving>,
    /// 本次运行里上一次迁移没有完成的原因。
    pub last_error: Option<String>,
    /// 还留着旧数据的目录，最近的在前。已经清空或删除的不再列出。
    pub previous: Vec<PathBuf>,
}

impl Status {
    pub fn is_default(&self) -> bool {
        same(&self.dir, &self.default_dir)
    }

    /// 还没切换到新目录时可以取消。
    pub fn can_cancel(&self) -> bool {
        self.moving.is_some()
    }

    pub(crate) fn load() -> Self {
        Self::read(Layout::system(), env_override())
    }

    /// 界面测试没有指定状态时用的固定状态。测试数据目录的名称带随机数，画面对比需要固定的路径。
    #[cfg(test)]
    pub(crate) fn sample() -> Self {
        let dir = PathBuf::from(r"C:\Users\Me\AppData\Roaming\Daozai");
        Self {
            dir: dir.clone(),
            default_dir: dir,
            env_override: false,
            moving: None,
            last_error: None,
            previous: Vec::new(),
        }
    }

    /// `env_override`：环境变量 `DAOZAI_DATA_DIR` 生效时目录由它决定，不看位置记录。
    fn read(layout: Option<Layout>, env_override: bool) -> Self {
        let default_dir = layout
            .as_ref()
            .map(|layout| layout.default_dir.clone())
            .unwrap_or_else(crate::model::default_dir);
        let (dir, moving, mut previous) = if env_override {
            (crate::model::config_dir(), None, Vec::new())
        } else {
            match layout {
                Some(layout) => match load(&layout) {
                    Ok(Some(state)) => {
                        let dir = state.dir.clone().unwrap_or_else(|| layout.default_dir.clone());
                        (dir, state.moving, state.previous)
                    }
                    _ => (layout.default_dir.clone(), None, Vec::new()),
                },
                None => (default_dir.clone(), None, Vec::new()),
            }
        };
        // 用户自己删掉旧数据之后，这一项就不用再提示；只剩一份说明文件的也不算旧数据。
        previous.retain(|old| !same(old, &dir) && place(old) == Place::Full && !holds_only_marker(old));
        let last_error = LAST_ERROR.lock().unwrap_or_else(|error| error.into_inner()).clone();
        Self { dir, default_dir, env_override, moving, last_error, previous }
    }
}

// ---------- 文件树操作 ----------

#[derive(Clone, Copy, Eq, PartialEq)]
enum Kind {
    Missing,
    File,
    Dir,
    /// 目录链接（符号链接、目录联接）。
    Link,
    /// 设备等其他类型，一律不碰。
    Other,
}

fn kind(path: &Path) -> Kind {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Kind::Link,
        Ok(metadata) if metadata.is_dir() => Kind::Dir,
        Ok(metadata) if metadata.is_file() => Kind::File,
        Ok(_) => Kind::Other,
        Err(_) => Kind::Missing,
    }
}

fn link_error(path: &Path) -> io::Error {
    io::Error::other(format!("目录链接 {}", path.display()))
}

/// 目录的直接子项，按名称排序，结果稳定便于核对和续做。
fn entries(dir: &Path) -> io::Result<Vec<OsString>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        out.push(entry?.file_name());
    }
    out.sort();
    Ok(out)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Place {
    Absent,
    Empty,
    Full,
}

/// 目标位置现在的状态。读不了的目录（没有权限、不是文件夹）当作不能用。
fn place(path: &Path) -> Place {
    match fs::read_dir(path) {
        Ok(mut entries) => match entries.next() {
            None => Place::Empty,
            // 第一项就读不出时无法确认是否为空，按不能用处理。
            Some(_) => Place::Full,
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => Place::Absent,
        Err(_) => Place::Full,
    }
}

/// 说明文件的内容。有些编辑器保存时会在开头加字节序标记，读的时候去掉。
fn marker_text(dir: &Path) -> Option<String> {
    let text = fs::read_to_string(dir.join(MARKER_FILE)).ok()?;
    Some(text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned())
}

/// 说明文件是不是岛仔写的。
fn marker_valid(dir: &Path) -> bool {
    marker_text(dir).is_some_and(|text| text.lines().any(|line| line.trim() == "format=1"))
}

/// 说明文件里记的「数据迁到了哪里」。
fn moved_to(dir: &Path) -> Option<PathBuf> {
    let text = marker_text(dir)?;
    let line = text.lines().map(str::trim).find_map(|line| line.strip_prefix("moved-to="))?;
    let path = Path::new(line.trim());
    path.is_absolute().then(|| path.to_owned())
}

/// 文件夹里除了岛仔自己的说明文件什么都没有：当作空文件夹，复制时会覆盖这份说明。
fn holds_only_marker(dir: &Path) -> bool {
    entries(dir).is_ok_and(|names| names.iter().all(|name| name.as_os_str() == MARKER_FILE)) && marker_valid(dir)
}

fn write_marker(dir: &Path) -> io::Result<()> {
    crate::model::atomic_write(&dir.join(MARKER_FILE), MARKER.as_bytes())
}

/// 数据迁走以后写在旧目录里的说明：这里留下的是旧数据，数据现在在 `to`。
fn note(to: &Path) -> String {
    format!(
        "岛仔的数据已经迁到别的文件夹，这里留下的是迁移时的旧数据，确认不再需要后可以自行删除。\nmoved-to={}\n这份说明文件由岛仔创建，请勿删除或修改。\nformat=1\n",
        to.display()
    )
}

/// 统计一项数据的大小，顺便找出里面不能进入的项（目录链接等）。
fn measure(path: &Path, links: &mut Vec<PathBuf>) -> io::Result<u64> {
    match kind(path) {
        Kind::Dir => {
            let mut total = 0;
            for name in entries(path)? {
                total += measure(&path.join(name), links)?;
            }
            Ok(total)
        }
        Kind::File => Ok(fs::symlink_metadata(path)?.len()),
        Kind::Link | Kind::Other => {
            links.push(path.to_owned());
            Ok(0)
        }
        Kind::Missing => Err(io::Error::other(format!("找不到 {}", path.display()))),
    }
}

fn copy_tree(from: &Path, to: &Path, progress: &mut dyn Progress) -> io::Result<()> {
    match kind(from) {
        Kind::Dir => {
            fs::create_dir_all(to)?;
            if kind(to) != Kind::Dir {
                return Err(io::Error::other(format!("无法创建文件夹 {}", to.display())));
            }
            for name in entries(from)? {
                copy_tree(&from.join(&name), &to.join(&name), progress)?;
            }
            Ok(())
        }
        Kind::File => {
            let length = fs::symlink_metadata(from)?.len();
            // 续做时目标处可能留着上次复制的只读文件，先去掉只读再覆盖。
            if let Ok(metadata) = fs::symlink_metadata(to) {
                if metadata.permissions().readonly() {
                    let mut permissions = metadata.permissions();
                    permissions.set_readonly(false);
                    fs::set_permissions(to, permissions)?;
                }
            }
            fs::copy(from, to)?;
            progress.copied(length);
            Ok(())
        }
        Kind::Link => Err(link_error(from)),
        Kind::Missing => Err(io::Error::other(format!("找不到 {}", from.display()))),
        Kind::Other => Err(io::Error::other(format!("无法迁移 {}", from.display()))),
    }
}

/// 新旧两处逐项核对：每个文件都在且大小一致，每个文件夹都在。只看属性，不读内容。
fn verify_tree(from: &Path, to: &Path) -> io::Result<()> {
    match kind(from) {
        Kind::Dir => {
            if kind(to) != Kind::Dir {
                return Err(io::Error::other(format!("新目录缺少文件夹 {}", from.display())));
            }
            for name in entries(from)? {
                verify_tree(&from.join(&name), &to.join(&name))?;
            }
            Ok(())
        }
        Kind::File => {
            let expected = fs::symlink_metadata(from)?.len();
            match fs::symlink_metadata(to) {
                Ok(found) if found.is_file() && found.len() == expected => Ok(()),
                _ => Err(io::Error::other(format!("新目录里的 {} 与原文件不一致", from.display()))),
            }
        }
        Kind::Link => Err(link_error(from)),
        Kind::Missing | Kind::Other => Err(io::Error::other(format!("无法核对 {}", from.display()))),
    }
}

// ---------- 检查 ----------

fn system_location(path: &Path) -> String {
    format!(
        "{}{}",
        crate::tr!(
            "这个位置是系统或其他程序在用的，不能用作数据目录：",
            "This location belongs to Windows or another app and cannot hold the data folder: "
        ),
        path.display()
    )
}

/// 数据目录不能是磁盘根目录、系统位置，也不能和它们互相包含。
fn check_location(layout: &Layout, path: &Path) -> Result<(), String> {
    if is_root(path) {
        return Err(format!(
            "{}{}",
            crate::tr!("不能使用磁盘根目录：", "A drive root cannot be used: "),
            path.display()
        ));
    }
    let text = key(path);
    for dir in &layout.reserved {
        let dir = key(dir);
        if text == dir || inside(&dir, &text) {
            return Err(system_location(path));
        }
    }
    for dir in &layout.system {
        let dir = key(dir);
        if text == dir || inside(&text, &dir) {
            return Err(system_location(path));
        }
    }
    if let Some(exe_dir) = &layout.exe_dir {
        let dir = key(exe_dir);
        if text == dir || inside(&text, &dir) || inside(&dir, &text) {
            return Err(format!(
                "{}{}",
                crate::tr!(
                    "数据目录不能和岛仔程序所在目录放在一起：",
                    "The data folder cannot overlap the Daozai program folder: "
                ),
                path.display()
            ));
        }
    }
    Ok(())
}

/// 作为迁移起点的旧目录：必须是默认目录，或带有说明文件的自定义目录。
fn check_source(layout: &Layout, from: &Path) -> Result<(), String> {
    if kind(from) != Kind::Dir {
        return Err(format!(
            "{}{}",
            crate::tr!("找不到当前的数据目录：", "The current data folder cannot be found: "),
            from.display()
        ));
    }
    check_location(layout, from)?;
    if !same(from, &layout.default_dir) && !marker_valid(from) {
        return Err(format!(
            "{}{MARKER_FILE}{}",
            crate::tr!("当前数据目录里没有岛仔的说明文件 ", "The current data folder has no Daozai marker file "),
            crate::tr!(
                "，无法确认它属于岛仔。为安全起见没有迁移；可以取消更改，继续使用当前目录。",
                ", so Daozai cannot confirm it owns this folder. Nothing was copied; cancel the change to keep using it."
            )
        ));
    }
    Ok(())
}

/// 目标位置现在能不能用：选定目标时和迁移开始时都检查。`previous` 是留着旧数据的目录。
fn check_target_now(layout: &Layout, previous: &[PathBuf], from: &Path, to: &Path) -> Result<(), String> {
    if !to.is_absolute() {
        return Err(crate::tr!(
            "位置记录里的目标目录不是完整路径，迁移没有继续。",
            "The recorded target folder is not a full path. Nothing was copied."
        )
        .to_owned());
    }
    match kind(to) {
        Kind::Dir | Kind::Missing => {}
        Kind::Link => {
            return Err(format!(
                "{}{}",
                crate::tr!(
                    "不能选择目录链接，为避免写到别处请选择实际的文件夹：",
                    "A folder link cannot be used, so that files elsewhere stay untouched. Choose the actual folder: "
                ),
                to.display()
            ));
        }
        Kind::File | Kind::Other => {
            return Err(format!(
                "{}{}",
                crate::tr!("所选位置不是文件夹：", "The selected location is not a folder: "),
                to.display()
            ));
        }
    }
    check_location(layout, to)?;
    let (from_key, to_key) = (key(from), key(to));
    if inside(&to_key, &from_key) {
        return Err(format!(
            "{}{}",
            crate::tr!("新目录不能放在当前数据目录里面：", "The new folder cannot be inside the current data folder: "),
            to.display()
        ));
    }
    if inside(&from_key, &to_key) {
        return Err(format!(
            "{}{}",
            crate::tr!("新目录不能包含当前数据目录：", "The new folder cannot contain the current data folder: "),
            to.display()
        ));
    }
    // 新目录必须是空的：岛仔不删除、不覆盖别人的文件，也不把旧数据和新数据混在一起。
    if place(to) == Place::Full && !holds_only_marker(to) {
        let text = if previous.iter().any(|old| same(old, to)) || moved_to(to).is_some() {
            crate::tr!(
                "这个文件夹里还留着上次迁出的旧数据。岛仔不删除旧数据，请先打开它，把里面的内容删除或移走，然后再迁移：",
                "This folder still holds the old data from an earlier move. Daozai never deletes old data itself. Open it, delete or move its contents, then try again: "
            )
        } else {
            crate::tr!("所选文件夹不是空的，里面已经有文件或文件夹：", "The selected folder is not empty: ")
        };
        return Err(format!("{text}{}", to.display()));
    }
    #[cfg(windows)]
    check_drive(to)?;
    Ok(())
}

#[cfg(windows)]
fn check_drive(to: &Path) -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    // DRIVE_FIXED：本地硬盘。可移动磁盘、光盘和网络位置在登录时可能还没就绪，数据放上去会找不到。
    const DRIVE_FIXED: u32 = 3;
    let wide = wide_root(to);
    if unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) } != DRIVE_FIXED {
        return Err(format!(
            "{}{}",
            crate::tr!(
                "请选择本地硬盘上的文件夹，可移动磁盘和网络位置不能用作数据目录：",
                "Choose a folder on a local internal drive. Removable and network locations cannot hold the data folder: "
            ),
            to.display()
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn wide_root(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.ancestors().last().unwrap_or(path).as_os_str().encode_wide().chain(Some(0)).collect()
}

/// 复制前确认目标盘放得下：旧目录的数据要整份再放一遍。
#[cfg(windows)]
fn check_space(to: &Path, total: u64) -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide = wide_root(to);
    let mut available = 0u64;
    let found = unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut available), None, None) }.is_ok();
    if found && available < total.saturating_add(64 * 1024 * 1024) {
        let size = total as f64 / 1_000_000_000.0;
        return Err(crate::tr!(
            "目标磁盘空间不够，迁移需要大约 {size:.1} GB 的可用空间。",
            "The destination drive does not have enough free space. The move needs about {size:.1} GB.";
            size = size
        ));
    }
    Ok(())
}

/// 选定目标时的检查，不改任何东西。`restore` 表示目标是默认目录。
fn check_target(layout: &Layout, previous: &[PathBuf], from: &Path, to: &Path, restore: bool) -> Result<(), String> {
    if !to.is_absolute() {
        return Err(crate::tr!("请选择完整路径的文件夹。", "Choose a folder with a full path.").to_owned());
    }
    if !restore && same(to, &layout.default_dir) {
        return Err(crate::tr!(
            "这就是默认目录，请使用「恢复默认目录」。",
            "This is the default folder. Use Restore Default Folder instead."
        )
        .to_owned());
    }
    check_target_now(layout, previous, from, to)?;
    // 迁移要复制全部数据：有目录链接时进不去，空间不够也放不下，选定时就说明。
    let mut links = Vec::new();
    let total = measure(from, &mut links).map_err(|error| error.to_string())?;
    if let Some(link) = links.first() {
        return Err(format!(
            "{}{}",
            crate::tr!(
                "数据目录里有目录链接，复制时不能进入它，为避免动到别处的文件没有迁移：",
                "The data folder contains a folder link, which cannot be copied without touching files elsewhere. Nothing was copied: "
            ),
            link.display()
        ));
    }
    #[cfg(windows)]
    check_space(to, total)?;
    #[cfg(not(windows))]
    let _ = total;
    Ok(())
}

// ---------- 迁移 ----------

fn unsaved(error: &io::Error) -> String {
    format!(
        "{}{error}",
        crate::tr!("无法保存数据目录的位置记录：", "Could not save the data folder location: ")
    )
}

fn unreadable(error: &io::Error) -> String {
    format!(
        "{}{error}",
        crate::tr!("无法读取当前数据目录里的内容：", "Could not read the contents of the current data folder: ")
    )
}

/// 复制失败的说明。5（拒绝访问）、32（占用）、33（锁定）多半是有程序正在使用这些文件。
fn describe(error: &io::Error, name: &OsStr) -> String {
    let name = name.to_string_lossy();
    match error.raw_os_error() {
        Some(5 | 32 | 33) => format!(
            "{name}{}",
            crate::tr!(
                " 正被其他程序使用，或没有访问权限。请关闭正在使用数据目录的程序，例如登录用的浏览器窗口，然后重试。",
                " is in use by another program, or access is denied. Close programs using the data folder, for example the sign-in browser window, then try again."
            )
        ),
        _ => format!(
            "{name}{}{error}{}",
            crate::tr!(" 无法复制（", " could not be copied ("),
            crate::tr!("）：", "): ")
        ),
    }
}

fn links_message(links: &[PathBuf]) -> String {
    let mut message = format!(
        "{}{}",
        crate::tr!(
            "数据目录里有目录链接或无法识别的项，为避免动到别处的文件，岛仔没有迁移。请先处理：\n",
            "The data folder contains folder links or unknown items. Nothing was copied so that files elsewhere stay untouched. Remove them first:\n"
        ),
        links[0].display()
    );
    for link in links.iter().skip(1).take(4) {
        message.push_str("\n");
        message.push_str(&link.display().to_string());
    }
    message
}

/// 当前使用的数据目录。
fn current_dir(layout: &Layout, state: &State) -> PathBuf {
    state.dir.clone().filter(|path| path.is_absolute()).unwrap_or_else(|| layout.default_dir.clone())
}

/// 执行待处理的迁移。`Err` 是没有完成的原因，这时旧目录里的数据原样保留，岛仔继续使用旧目录。
fn run_pending(layout: &Layout, state: &mut State, progress: &mut dyn Progress) -> Result<(), String> {
    let Some(moving) = state.moving.clone() else {
        return Err(crate::tr!("没有待处理的迁移。", "There is no pending move.").to_owned());
    };
    let (from, to) = (current_dir(layout, state), moving.to);
    if same(&from, &to) {
        state.moving = None;
        return save(layout, state).map_err(|error| unsaved(&error));
    }
    if moving.phase == Phase::Plan {
        // 还没动过任何文件：起点或目标已经不合适，就直接取消这次更改。
        let problem = check_source(layout, &from)
            .err()
            .or_else(|| check_target_now(layout, &state.previous, &from, &to).err());
        if let Some(message) = problem {
            state.moving = None;
            save(layout, state).map_err(|error| unsaved(&error))?;
            return Err(format!(
                "{}{message}",
                crate::tr!("已取消这次更改，数据目录没有变化。", "The change was cancelled and the data folder is unchanged. ")
            ));
        }
    } else {
        check_source(layout, &from)?;
    }
    copy_all(layout, state, &from, &to, progress)
}

/// 从这一步起位置记录里写着「正在复制」。
fn set_phase(layout: &Layout, state: &mut State, phase: Phase) -> Result<(), String> {
    if let Some(moving) = state.moving.as_mut() {
        moving.phase = phase;
    }
    save(layout, state).map_err(|error| unsaved(&error))
}

/// 把 `from` 里的全部数据复制到 `to`，逐项核对，通过后切换。旧目录不动，里面的数据原样保留。
fn copy_all(layout: &Layout, state: &mut State, from: &Path, to: &Path, progress: &mut dyn Progress) -> Result<(), String> {
    let items = entries(from).map_err(|error| unreadable(&error))?;
    // 先统计再动手：有目录链接时一个文件都不复制。
    let mut links = Vec::new();
    let mut total = 0;
    for name in &items {
        total += measure(&from.join(name), &mut links).map_err(|error| describe(&error, name))?;
    }
    if !links.is_empty() {
        return Err(links_message(&links));
    }
    #[cfg(windows)]
    check_space(to, total)?;
    fs::create_dir_all(to).map_err(|_| {
        format!(
            "{}{}",
            crate::tr!("无法创建目标目录：", "Could not create the target folder: "),
            to.display()
        )
    })?;
    if kind(to) != Kind::Dir {
        return Err(format!(
            "{}{}",
            crate::tr!(
                "目标位置是目录链接，为避免写到别处没有复制：",
                "The target is a folder link. Nothing was copied so that files elsewhere stay untouched: "
            ),
            to.display()
        ));
    }
    // 从这一步起目标里才有本功能写入的文件；之前出错的话，下次启动仍按「还没动过」检查目标。
    set_phase(layout, state, Phase::Copy)?;
    progress.start(total);
    let mut failed = None;
    for name in &items {
        if let Err(error) = copy_tree(&from.join(name), &to.join(name), progress) {
            failed = Some(describe(&error, name));
            break;
        }
    }
    progress.finish();
    if let Some(message) = failed {
        return Err(message);
    }
    for name in &items {
        verify_tree(&from.join(name), &to.join(name)).map_err(|error| describe(&error, name))?;
    }
    switch(layout, state, from, to).map_err(|error| unsaved(&error))
}

/// 切换到新目录：说明文件先写好，再改位置记录。旧目录里的数据原样保留，说明文件里记下迁到了哪里；
/// 默认目录里的说明始终指向当前目录。
fn switch(layout: &Layout, state: &mut State, from: &Path, to: &Path) -> io::Result<()> {
    let custom = !same(to, &layout.default_dir);
    if custom {
        write_marker(to)?;
    }
    let current = normalize(to);
    state.dir = custom.then(|| current.clone());
    // 用户自己清掉的旧目录不再记着；只剩一份说明文件的也不算旧数据。
    state.previous.retain(|old| place(old) == Place::Full && !holds_only_marker(old));
    let text = key(from);
    state.previous.retain(|old| key(old) != text);
    state.previous.insert(0, normalize(from));
    state.previous.truncate(PREVIOUS_LIMIT);
    state.moving = None;
    let saved = save(layout, state);
    // 离开的那个目录里，说明改成「迁到了哪里」。写不进去也不影响这次迁移：位置记录才是依据，
    // 默认目录那一份启动时还会再补。
    let _ = crate::model::atomic_write(&from.join(MARKER_FILE), note(&current).as_bytes());
    if custom {
        point_default_note_to(layout, &current);
    }
    saved
}

/// 让默认目录里的说明指向当前目录：迁移时没写成、或者更早的版本留下的旧指向，都在这里补上。
fn point_default_note_to(layout: &Layout, dir: &Path) {
    if same(dir, &layout.default_dir) || moved_to(&layout.default_dir).as_deref() == Some(dir) {
        return;
    }
    let _ = fs::create_dir_all(&layout.default_dir);
    let _ = crate::model::atomic_write(&layout.default_dir.join(MARKER_FILE), note(dir).as_bytes());
}

/// 取消还没切换的迁移，返回需要告诉用户的事项。
fn cancel_move(layout: &Layout, state: &mut State) -> Result<Vec<String>, String> {
    let Some(moving) = state.moving.clone() else {
        return Ok(Vec::new());
    };
    let mut notes = Vec::new();
    // 复制到一半时目标里是本功能写进去的文件。岛仔不删除文件，只在提示里说明位置。
    if moving.phase == Phase::Copy && place(&moving.to) == Place::Full {
        notes.push(format!(
            "{}{}",
            crate::tr!(
                "目标文件夹里有复制到一半的文件，不需要可以手动删除：",
                "The target folder holds files from the interrupted copy. Delete them manually if not needed: "
            ),
            moving.to.display()
        ));
    }
    state.moving = None;
    save(layout, state).map_err(|error| unsaved(&error))?;
    Ok(notes)
}

// ---------- 对外操作 ----------

fn env_override() -> bool {
    std::env::var_os("DAOZAI_DATA_DIR").is_some()
}

fn changeable() -> Result<Layout, String> {
    if env_override() {
        return Err(crate::tr!(
            "数据目录由环境变量 DAOZAI_DATA_DIR 指定，不能在这里更改。",
            "The data folder is set by the DAOZAI_DATA_DIR environment variable and cannot be changed here."
        )
        .to_owned());
    }
    Layout::system().ok_or_else(|| {
        crate::tr!(
            "找不到用来记录数据目录位置的系统文件夹，无法更改。",
            "The system folder for recording the data folder location is unavailable. It cannot be changed."
        )
        .to_owned()
    })
}

fn pending_message() -> String {
    crate::tr!(
        "上一次更改还没有完成，请先取消，或重启岛仔完成迁移。",
        "A previous change is still pending. Cancel it, or restart Daozai to finish the move."
    )
    .to_owned()
}

/// 没有自定义时使用的数据目录：`%APPDATA%\Daozai`。
pub fn default_dir() -> PathBuf {
    Layout::system().map(|layout| layout.default_dir).unwrap_or_else(crate::model::default_dir)
}

/// 选好文件夹后先检查，不改任何东西。`to` 为 `None` 表示恢复默认目录。
pub fn check(to: Option<&Path>) -> Result<(), String> {
    check_in(&changeable()?, to)
}

fn check_in(layout: &Layout, to: Option<&Path>) -> Result<(), String> {
    let state = load(layout).ok().flatten().unwrap_or_default();
    if state.moving.is_some() {
        return Err(pending_message());
    }
    let restore = to.is_none();
    if restore && state.dir.is_none() {
        return Err(crate::tr!(
            "岛仔已经在使用默认数据目录。",
            "Daozai is already using the default data folder."
        )
        .to_owned());
    }
    let from = current_dir(layout, &state);
    // 当前目录本身也要先确认属于岛仔，免得确认之后每次启动都失败。
    check_source(layout, &from)?;
    check_target(layout, &state.previous, &from, to.unwrap_or(&layout.default_dir), restore)
}

/// 记下迁移计划，重启时执行。`to` 为 `None` 表示恢复默认目录。
pub fn plan(to: Option<&Path>) -> Result<PathBuf, String> {
    plan_in(&changeable()?, to)
}

fn plan_in(layout: &Layout, to: Option<&Path>) -> Result<PathBuf, String> {
    check_in(layout, to)?;
    let mut state = load(layout).ok().flatten().unwrap_or_default();
    let to = normalize(to.unwrap_or(&layout.default_dir));
    state.moving = Some(Moving { phase: Phase::Plan, to: to.clone() });
    save(layout, &state).map_err(|error| unsaved(&error))?;
    invalidate();
    Ok(to)
}

/// 取消还没执行的迁移，返回需要告诉用户的事项。
pub fn cancel() -> Result<Vec<String>, String> {
    cancel_in(&changeable()?)
}

fn cancel_in(layout: &Layout) -> Result<Vec<String>, String> {
    let mut state = load(layout).ok().flatten().unwrap_or_default();
    let notes = cancel_move(layout, &mut state)?;
    invalidate();
    Ok(notes)
}

#[cfg(test)]
pub(crate) fn set_last_error(message: Option<String>) {
    *LAST_ERROR.lock().unwrap_or_else(|error| error.into_inner()) = message;
}

// ---------- 进度 ----------

trait Progress {
    fn start(&mut self, total: u64);
    fn copied(&mut self, bytes: u64);
    fn finish(&mut self);
}

#[cfg(any(test, not(windows)))]
struct Silent;

#[cfg(any(test, not(windows)))]
impl Progress for Silent {
    fn start(&mut self, _total: u64) {}
    fn copied(&mut self, _bytes: u64) {}
    fn finish(&mut self) {}
}

#[cfg(not(windows))]
fn progress_for(_to: &Path) -> Box<dyn Progress> {
    Box::new(Silent)
}

/// 复制进度窗。数据量小、几百毫秒内就完成时不弹出来。
#[cfg(windows)]
struct CopyProgress {
    dialog: Option<windows::Win32::UI::Shell::IProgressDialog>,
    com: bool,
    started: Option<Instant>,
    updated: Option<Instant>,
    done: u64,
    total: u64,
    title: Vec<u16>,
    text: Vec<u16>,
}

#[cfg(windows)]
impl CopyProgress {
    fn new(to: &Path) -> Self {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE};
        // 这时图形窗口还没创建，主线程还没有初始化 COM；初始化成功的话用完要配对释放。
        let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }.is_ok();
        let wide = |text: &str| text.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        Self {
            dialog: None,
            com,
            started: None,
            updated: None,
            done: 0,
            total: 0,
            title: wide(crate::tr!("岛仔：正在迁移数据目录", "Daozai: moving the data folder")),
            text: wide(&format!(
                "{}{}",
                crate::tr!(
                    "正在把数据复制到新的目录，请稍候，不要关闭岛仔。\n",
                    "Copying the data to the new folder. Please wait and keep Daozai open.\n"
                ),
                to.display()
            )),
        }
    }

    fn show(&mut self) {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
        use windows::Win32::UI::Shell::{
            IProgressDialog, CLSID_ProgressDialog, PROGDLG_NOCANCEL, PROGDLG_NOMINIMIZE,
        };
        let dialog: IProgressDialog = match unsafe { CoCreateInstance(&CLSID_ProgressDialog, None, CLSCTX_INPROC_SERVER) } {
            Ok(dialog) => dialog,
            Err(_) => return,
        };
        let shown = unsafe {
            dialog.SetTitle(PCWSTR(self.title.as_ptr())).is_ok()
                && dialog
                    .StartProgressDialog(HWND::default(), &dialog, PROGDLG_NOMINIMIZE | PROGDLG_NOCANCEL, None)
                    .is_ok()
                && dialog.SetLine(1, PCWSTR(self.text.as_ptr()), false, None).is_ok()
        };
        if shown {
            self.dialog = Some(dialog);
        }
    }

    /// 进度窗要靠消息循环刷新和拖动。
    fn pump(&self) {
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
        };
        let mut message = MSG::default();
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }

    fn release(&mut self) {
        if let Some(dialog) = self.dialog.take() {
            unsafe {
                let _ = dialog.StopProgressDialog();
            }
        }
        if self.com {
            self.com = false;
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

#[cfg(windows)]
fn progress_for(to: &Path) -> Box<dyn Progress> {
    Box::new(CopyProgress::new(to))
}

#[cfg(windows)]
impl Progress for CopyProgress {
    fn start(&mut self, total: u64) {
        self.total = total;
        self.started = Some(Instant::now());
    }

    fn copied(&mut self, bytes: u64) {
        self.done += bytes;
        self.pump();
        if self.dialog.is_none() {
            // 数据量小时几百毫秒就复制完，不弹窗打扰。
            if self.started.is_some_and(|at| at.elapsed() < Duration::from_millis(400)) {
                return;
            }
            self.show();
        }
        let due = self.updated.is_none_or(|at| at.elapsed() >= Duration::from_millis(100));
        if due {
            self.updated = Some(Instant::now());
            if let Some(dialog) = &self.dialog {
                unsafe {
                    let _ = dialog.SetProgress64(self.done, self.total.max(1));
                }
            }
        }
    }

    fn finish(&mut self) {
        self.release();
    }
}

#[cfg(windows)]
impl Drop for CopyProgress {
    fn drop(&mut self) {
        self.release();
    }
}

// ---------- 启动 ----------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Startup {
    Continue,
    /// 已经向用户说明情况，本次不启动。
    Exit,
}

/// 启动时调用，必须在确认没有其他岛仔实例之后：完成待处理的迁移，并确认当前目录可用。
pub fn startup() -> Startup {
    let Some(layout) = Layout::system() else {
        return Startup::Continue;
    };
    if env_override() {
        return Startup::Continue;
    }
    let recorded = kind(&layout.state_dir.join(STATE_FILE)) != Kind::Missing;
    let mut state = match load(&layout) {
        Ok(state) => state.unwrap_or_default(),
        Err(error) => {
            // 记录损坏时只能按默认目录启动，告诉用户数据可能还在自定义目录里。
            invalidate();
            warn(&format!(
                "{}\n\n{}{error}",
                crate::tr!(
                    "数据目录的位置记录读不出来，岛仔先使用默认目录。如果之前更改过数据目录，数据仍在原来的自定义目录里，没有丢失。",
                    "The data folder location record cannot be read, so Daozai will use the default folder. If you changed the data folder before, your data is still in that folder."
                ),
                crate::tr!("位置记录：", "Location record: ")
            ));
            State::new()
        }
    };
    // 位置记录不在了，靠默认目录里的说明找回了自定义目录：把记录补上。
    if !recorded && state.dir.is_some() {
        let _ = save(&layout, &state);
    }
    if state.moving.is_some() {
        let before = current_dir(&layout, &state);
        let target = state.moving.as_ref().map(|moving| moving.to.clone()).unwrap_or_default();
        let mut progress = progress_for(&target);
        let result = run_pending(&layout, &mut state, progress.as_mut());
        invalidate();
        let folder = current_dir(&layout, &state);
        let outcome = match &result {
            Ok(()) => "完成".to_owned(),
            Err(message) => format!("没有完成：{}", message.replace('\n', " ")),
        };
        crate::resources::append_log(
            &crate::model::config_dir().join("diagnostics"),
            "data-location.log",
            &format!("{} 数据目录 {} {outcome}", chrono::Local::now().to_rfc3339(), folder.display()),
        );
        match result {
            // 旧目录里的数据留在原处，提醒用户位置。
            Ok(()) => info(&moved_message(&folder, &before)),
            Err(message) => {
                *LAST_ERROR.lock().unwrap_or_else(|error| error.into_inner()) = Some(message.clone());
                // 目标已经不合适时，这次更改在启动时就已经取消，不会再试。
                let retry = if state.moving.is_some() {
                    format!(
                        "\n\n{}",
                        crate::tr!(
                            "下次启动会再试一次。可以在「设置 → 关于」里取消这次更改。",
                            "Daozai will try again on the next start. You can cancel the change in Settings → About."
                        )
                    )
                } else {
                    String::new()
                };
                warn(&format!(
                    "{}\n\n{}{retry}",
                    crate::tr!(
                        "数据目录的更改没有完成，旧目录里的数据原样保留，岛仔继续使用原来的目录。",
                        "The data folder change did not finish. The data in the old folder is untouched and Daozai keeps using it."
                    ),
                    message
                ));
            }
        }
    }
    // 自定义目录找不到时不能悄悄改用默认目录，那会让岛仔以空数据启动。
    if let Some(dir) = state.dir.clone() {
        if fs::read_dir(&dir).is_err() {
            return missing_folder(&layout, &mut state, &dir);
        }
        // 默认目录里的说明始终指向当前目录，位置记录丢失时靠它找回。
        point_default_note_to(&layout, &dir);
    }
    Startup::Continue
}

fn moved_message(folder: &Path, old: &Path) -> String {
    format!(
        "{}\n{}\n\n{}{}",
        crate::tr!("数据目录已更改，数据已复制到：", "The data folder has been changed. The data was copied to:"),
        folder.display(),
        crate::tr!(
            "旧目录里的数据原样保留，岛仔不会删除它。确认新目录使用正常后，可以在「设置 → 关于」打开旧目录自行删除：",
            "The data in the old folder was kept; Daozai never deletes it. Once the new folder works, open the old folder in Settings → About and delete it yourself: "
        ),
        old.display()
    )
}

fn missing_folder(layout: &Layout, state: &mut State, dir: &Path) -> Startup {
    let use_default = ask(&format!(
        "{}\n{}\n\n{}\n\n{}",
        crate::tr!("岛仔找不到数据目录：", "Daozai cannot find its data folder:"),
        dir.display(),
        crate::tr!(
            "可能是所在的磁盘没有连接。请连接后重新启动岛仔。",
            "The drive it is on may be disconnected. Connect it and start Daozai again."
        ),
        crate::tr!(
            "要改用默认数据目录启动吗？选「是」会以默认目录（可能是空的）启动，原目录里的数据不会被改动，但之后需要手动复制回来才能继续使用。",
            "Start with the default data folder instead? Yes starts with the default folder, which may be empty. The data in the original folder is not changed, but must be copied back manually to use it again."
        )
    ));
    if !use_default {
        return Startup::Exit;
    }
    state.dir = None;
    state.moving = None;
    match save(layout, state) {
        Ok(()) => {
            invalidate();
            Startup::Continue
        }
        Err(error) => {
            warn(&unsaved(&error));
            Startup::Exit
        }
    }
}

// ---------- 提示框 ----------

#[cfg(windows)]
fn show(text: &str, flags: windows::Win32::UI::WindowsAndMessaging::MESSAGEBOX_STYLE) -> i32 {
    use windows::core::{w, PCWSTR};
    use windows::Win32::UI::WindowsAndMessaging::MessageBoxW;
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    unsafe { MessageBoxW(None, PCWSTR(wide.as_ptr()), w!("岛仔"), flags) }.0 as i32
}

#[cfg(not(windows))]
fn show(text: &str, yes_no: bool) -> bool {
    eprintln!("{text}");
    !yes_no
}

fn warn(text: &str) {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{MB_ICONWARNING, MB_OK, MB_SETFOREGROUND};
        show(text, MB_OK | MB_ICONWARNING | MB_SETFOREGROUND);
    }
    #[cfg(not(windows))]
    show(text, false);
}

fn info(text: &str) {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND};
        show(text, MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND);
    }
    #[cfg(not(windows))]
    show(text, false);
}

/// 是／否确认框，默认选「否」。
pub fn ask(text: &str) -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{
            IDYES, MB_DEFBUTTON2, MB_ICONQUESTION, MB_YESNO, MB_SETFOREGROUND,
        };
        show(text, MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_SETFOREGROUND) == IDYES.0
    }
    #[cfg(not(windows))]
    {
        show(text, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 用例结束后清掉自己的临时目录。
    struct Cleanup(PathBuf);

    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// 临时目录里搭一套和正式环境同样关系的位置：默认目录在 Roaming 里，位置记录在 Local 里。
    fn fixture(tag: &str) -> (Layout, Cleanup) {
        let root = std::env::temp_dir().join(format!("daozai-data-location-{}-{tag}", std::process::id()));
        let layout = Layout {
            default_dir: root.join("Roaming").join("Daozai"),
            state_dir: root.join("Local").join("Daozai"),
            reserved: vec![root.join("Roaming")],
            system: vec![root.join("Windows")],
            exe_dir: Some(root.join("Program")),
        };
        fs::create_dir_all(&layout.default_dir).unwrap();
        fs::create_dir_all(&layout.state_dir).unwrap();
        fs::create_dir_all(root.join("Windows")).unwrap();
        (layout, Cleanup(root))
    }

    /// 临时根目录下、和默认目录同级的一项。
    fn sibling(layout: &Layout, name: &str) -> PathBuf {
        layout.state_dir.parent().unwrap().parent().unwrap().join(name)
    }

    fn seed(dir: &Path) {
        fs::create_dir_all(dir.join("diagnostics")).unwrap();
        fs::create_dir_all(dir.join("local-plugins").join("example.todo")).unwrap();
        fs::write(dir.join("settings.txt"), "pet=1\nlanguage=zh\n").unwrap();
        fs::write(dir.join("todo.txt"), "买牛奶\n").unwrap();
        fs::write(dir.join("diagnostics").join("lyrics.log"), "第一行\n").unwrap();
        fs::write(dir.join("local-plugins").join("example.todo").join("data.json"), "{\"n\":1}").unwrap();
    }

    fn planned(to: &Path) -> State {
        State { moving: Some(Moving { phase: Phase::Plan, to: to.to_owned() }), ..State::new() }
    }

    fn copying(to: &Path) -> State {
        State { moving: Some(Moving { phase: Phase::Copy, to: to.to_owned() }), ..State::new() }
    }

    fn run(layout: &Layout, state: &mut State) -> Result<(), String> {
        run_pending(layout, state, &mut Silent)
    }

    const ITEMS: [&str; 4] = ["diagnostics", "local-plugins", "settings.txt", "todo.txt"];

    #[test]
    fn the_feature_never_deletes_or_moves_files() {
        // 正式代码里不允许出现删除和改名：迁移只做复制和写自己的说明文件、位置记录。
        // 检出后换行符可能是 CRLF，先统一再找测试模块的位置。
        let source = include_str!("data_location.rs").replace("\r\n", "\n");
        let shipped = source.split("#[cfg(test)]\nmod tests").next().unwrap();
        for call in ["remove_dir_all", "remove_dir(", "remove_file(", "rename("] {
            assert!(!shipped.contains(call), "迁移功能不删除也不移动文件，但代码里出现了 {call}");
        }
    }

    #[test]
    fn location_record_round_trips_and_tolerates_newer_fields() {
        let (layout, _cleanup) = fixture("record");
        let state = State {
            dir: Some(PathBuf::from(r"D:\岛仔 Data")),
            moving: Some(Moving { phase: Phase::Copy, to: PathBuf::from(r"E:\新位置") }),
            previous: vec![PathBuf::from(r"C:\旧数据")],
            ..State::new()
        };
        save(&layout, &state).unwrap();
        assert_eq!(load(&layout).unwrap(), Some(state));
        let path = layout.state_dir.join(STATE_FILE);
        // 以后版本多出来的字段不影响读取。
        fs::write(&path, br#"{"format":1,"dir":"D:\\x","extra":{"a":1}}"#).unwrap();
        assert_eq!(load(&layout).unwrap().unwrap().dir, Some(PathBuf::from(r"D:\x")));
        // 相对路径不当作自定义目录；不认识的版本不使用。
        fs::write(&path, br#"{"format":1,"dir":"relative","previous":["relative"]}"#).unwrap();
        let loaded = load(&layout).unwrap().unwrap();
        assert!(loaded.dir.is_none() && loaded.previous.is_empty());
        fs::write(&path, br#"{"format":2,"dir":"D:\\x"}"#).unwrap();
        assert!(load(&layout).unwrap_err().contains("无法识别"));
        let (missing, _missing_cleanup) = fixture("record-missing");
        assert_eq!(load(&missing).unwrap(), None, "还没有位置记录");
    }

    // 这些用例都把位置直接传进去，不改进程级的环境变量，并行时不会影响别的用例。
    #[test]
    fn data_folder_follows_the_record_then_the_default_folder() {
        let (layout, _cleanup) = fixture("resolve");
        let resolver = Resolver::new();
        let located = Some(layout.clone());
        assert_eq!(resolver.resolve_in(&layout.default_dir, located.clone()), layout.default_dir);
        let custom = sibling(&layout, "Custom");
        save(&layout, &State { dir: Some(custom.clone()), ..State::new() }).unwrap();
        assert_eq!(
            resolver.resolve_in(&layout.default_dir, located.clone()),
            layout.default_dir,
            "记录只在第一次用到时读"
        );
        resolver.invalidate();
        assert_eq!(resolver.resolve_in(&layout.default_dir, located.clone()), custom, "记录变了之后重新读");
        // 位置记录丢了：没有线索时按默认目录；默认目录里的说明记着迁到了哪里，就照旧用自定义目录。
        fs::remove_file(layout.state_dir.join(STATE_FILE)).unwrap();
        resolver.invalidate();
        assert_eq!(resolver.resolve_in(&layout.default_dir, located.clone()), layout.default_dir);
        fs::create_dir_all(&custom).unwrap();
        write_marker(&custom).unwrap();
        fs::write(layout.default_dir.join(MARKER_FILE), note(&custom)).unwrap();
        resolver.invalidate();
        assert_eq!(resolver.resolve_in(&layout.default_dir, located), custom, "按默认目录里的说明找回自定义目录");
    }

    #[test]
    fn a_lost_location_record_is_recovered_from_the_note_in_the_default_folder() {
        let (layout, _cleanup) = fixture("recover");
        seed(&layout.default_dir);
        let to = sibling(&layout, "Moved");
        run(&layout, &mut planned(&to)).unwrap();
        fs::remove_file(layout.state_dir.join(STATE_FILE)).unwrap();
        // 记录丢了：照旧使用迁过去的目录，而不是默认目录里留下的旧数据。
        assert_eq!(
            load(&layout).unwrap().unwrap(),
            State { dir: Some(normalize(&to)), previous: vec![normalize(&layout.default_dir)], ..State::new() }
        );
        assert_eq!(
            Resolver::new().resolve_in(&layout.default_dir, Some(layout.clone())),
            normalize(&to),
            "启动时照旧使用迁过去的目录"
        );
        // 说明指向的文件夹已经不在、不是岛仔的、或者自己又迁走了：都按默认目录启动，由启动时提示。
        let far = sibling(&layout, "Far");
        fs::create_dir_all(&far).unwrap();
        fs::write(layout.default_dir.join(MARKER_FILE), note(&far)).unwrap();
        assert_eq!(load(&layout).unwrap(), None, "没有说明文件的文件夹不认");
        write_marker(&far).unwrap();
        assert_eq!(load(&layout).unwrap().unwrap().dir, Some(normalize(&far)));
        fs::write(far.join(MARKER_FILE), note(&to)).unwrap();
        assert_eq!(load(&layout).unwrap(), None, "自己也迁走了的目录不认");
        fs::remove_dir_all(&far).unwrap();
        assert_eq!(load(&layout).unwrap(), None, "已经不存在的目录不认");
        fs::write(layout.default_dir.join(MARKER_FILE), note(Path::new("relative"))).unwrap();
        assert_eq!(load(&layout).unwrap(), None, "相对路径不认");
        // 说明文件被编辑器改动过、开头多了字节序标记：照样认。
        fs::write(layout.default_dir.join(MARKER_FILE), format!("\u{feff}{}", note(&to))).unwrap();
        assert_eq!(load(&layout).unwrap().unwrap().dir, Some(normalize(&to)));
    }

    #[test]
    fn new_folder_must_be_empty_and_clear_of_data_and_system_locations() {
        let (layout, _cleanup) = fixture("target");
        let from = layout.default_dir.clone();
        seed(&from);
        let empty = sibling(&layout, "Empty");
        fs::create_dir_all(&empty).unwrap();
        let check = |to: &Path, restore: bool| check_target(&layout, &[], &from, to, restore).unwrap_err();
        assert!(check_target(&layout, &[], &from, &empty, false).is_ok());
        // 放在 Roaming 里的空文件夹可以用，和默认目录一样。
        let inside_roaming = from.parent().unwrap().join("Another");
        fs::create_dir_all(&inside_roaming).unwrap();
        assert!(check_target(&layout, &[], &from, &inside_roaming, false).is_ok());
        assert!(check(&from, false).contains("恢复默认目录"));
        let inner = from.join("inner");
        assert!(check(&inner, false).contains("不能放在当前数据目录里面"));
        assert!(check(from.parent().unwrap(), false).contains("不能用作数据目录"), "包含当前目录的位置也不能用");
        fs::write(empty.join("已有文件.txt"), "x").unwrap();
        assert!(check(&empty, false).contains("不是空的"), "目标里不能有别人的文件：岛仔不覆盖、不合并");
        fs::remove_file(empty.join("已有文件.txt")).unwrap();
        // 里面只剩岛仔自己的说明文件时当作空的：复制时覆盖的是岛仔自己的文件。
        fs::write(empty.join(MARKER_FILE), MARKER).unwrap();
        assert!(check_target(&layout, &[], &from, &empty, false).is_ok());
        fs::write(empty.join(MARKER_FILE), note(&from)).unwrap();
        assert!(check_target(&layout, &[], &from, &empty, false).is_ok());
        // 说明文件之外还有别的，或者说明文件不是岛仔写的：都算不是空的。
        fs::write(empty.join(MARKER_FILE), MARKER).unwrap();
        fs::write(empty.join("还有别的.txt"), "x").unwrap();
        assert!(check(&empty, false).contains("不是空的"));
        fs::remove_file(empty.join("还有别的.txt")).unwrap();
        fs::write(empty.join(MARKER_FILE), "format=2\n").unwrap();
        assert!(check(&empty, false).contains("不是空的"), "名字一样但不是岛仔写的说明文件不算岛仔的");
        fs::remove_file(empty.join(MARKER_FILE)).unwrap();
        assert!(check(&sibling(&layout, "Windows").join("Daozai"), false).contains("不能用作数据目录"));
        assert!(check(&sibling(&layout, "Program"), false).contains("程序所在目录"));
        assert!(check(Path::new(if cfg!(windows) { "C:\\" } else { "/" }), false).contains("根目录"));
        assert!(check(&sibling(&layout, ".."), false).contains("不能用作数据目录"), "上级目录不能选");
        // 恢复默认时，默认目录必须是空的。里面留着上次迁出的旧数据时，提示用户先自己清空。
        let custom = sibling(&layout, "Custom");
        fs::create_dir_all(&custom).unwrap();
        let stale = layout.default_dir.clone();
        let restore = check_target(&layout, &[stale], &custom, &layout.default_dir, true).unwrap_err();
        assert!(restore.contains("旧数据") && restore.contains("不删除旧数据"), "{restore}");
        let other = check_target(&layout, &[], &custom, &layout.default_dir, true).unwrap_err();
        assert!(other.contains("不是空的"), "{other}");
        fs::remove_dir_all(&layout.default_dir).unwrap();
        assert!(check_target(&layout, &[], &custom, &layout.default_dir, true).is_ok());
    }

    #[test]
    fn a_move_copies_the_data_and_leaves_the_old_folder_untouched() {
        let (layout, _cleanup) = fixture("copy");
        let from = layout.default_dir.clone();
        seed(&from);
        // 旧目录里还有用户自己放进去的文件，原样留着。
        fs::write(from.join("自己的笔记.txt"), "不能动").unwrap();
        let to = sibling(&layout, "Copied");
        run(&layout, &mut planned(&to)).unwrap();
        assert_eq!(fs::read_to_string(to.join("settings.txt")).unwrap(), "pet=1\nlanguage=zh\n");
        assert!(to.join("diagnostics").join("lyrics.log").is_file());
        assert!(to.join("local-plugins").join("example.todo").join("data.json").is_file());
        assert!(marker_valid(&to), "自定义目录要带说明文件");
        assert_eq!(moved_to(&to), None, "当前目录的说明不指向别处");
        // 不删除、不移动、不改名：旧目录里的东西一样不少，位置记下来给用户自己处理。
        assert_eq!(place(&from), Place::Full);
        for name in ITEMS {
            assert!(from.join(name).is_file() || from.join(name).is_dir(), "旧目录里的 {name} 应该还在");
        }
        assert_eq!(fs::read_to_string(from.join("自己的笔记.txt")).unwrap(), "不能动");
        assert_eq!(fs::read_to_string(to.join("自己的笔记.txt")).unwrap(), "不能动");
        // 旧目录里的说明改写成「迁到了哪里」。
        assert_eq!(moved_to(&from).as_deref(), Some(to.as_path()));
        let saved = load(&layout).unwrap().unwrap();
        assert_eq!(saved, State { dir: Some(normalize(&to)), previous: vec![normalize(&from)], ..State::new() });
    }

    #[test]
    #[cfg(windows)]
    fn copy_that_hits_an_open_file_stops_before_switching_and_resumes() {
        use std::os::windows::fs::OpenOptionsExt;
        let (layout, _cleanup) = fixture("copy-locked");
        seed(&layout.default_dir);
        let to = sibling(&layout, "Partial");
        // 有文件被别的程序独占打开：复制在它这里停下，切换不会发生。
        let held = fs::OpenOptions::new().read(true).share_mode(0).open(layout.default_dir.join("todo.txt")).unwrap();
        let mut state = planned(&to);
        let failure = run(&layout, &mut state).unwrap_err();
        assert!(failure.contains("正被其他程序使用"), "{failure}");
        assert!(layout.default_dir.join("todo.txt").is_file(), "旧目录里的数据原样保留");
        assert_eq!(load(&layout).unwrap().unwrap().dir, None, "没有切换到新目录");
        assert!(state.moving.is_some(), "计划保留，下次启动续做");
        assert_eq!(state.moving.as_ref().map(|moving| moving.phase), Some(Phase::Copy), "目标里已经有复制的内容");
        assert!(!to.join("todo.txt").exists(), "被占用的文件没有复制过去");
        assert!(to.join("diagnostics").join("lyrics.log").is_file(), "排在它前面的已经复制");
        // 占用解除后接着完成。
        drop(held);
        let mut state = State { moving: Some(Moving { phase: Phase::Copy, to: to.clone() }), ..State::new() };
        run(&layout, &mut state).unwrap();
        assert_eq!(fs::read_to_string(to.join("todo.txt")).unwrap(), "买牛奶\n");
        assert!(layout.default_dir.join("todo.txt").is_file(), "旧数据留在原处");
    }

    #[test]
    fn interrupted_copy_resumes_from_the_partial_target() {
        let (layout, _cleanup) = fixture("resume-copy");
        seed(&layout.default_dir);
        let to = sibling(&layout, "Half");
        // 上次复制到一半：一个文件没复制完，另一个还没开始。
        fs::create_dir_all(to.join("diagnostics")).unwrap();
        fs::write(to.join("settings.txt"), "pet").unwrap();
        fs::write(to.join("diagnostics").join("lyrics.log"), "第一行\n").unwrap();
        run(&layout, &mut copying(&to)).unwrap();
        assert_eq!(fs::read_to_string(to.join("settings.txt")).unwrap(), "pet=1\nlanguage=zh\n");
        assert!(to.join("local-plugins").join("example.todo").join("data.json").is_file());
        assert!(layout.default_dir.join("settings.txt").is_file(), "旧数据留在原处");
        let saved = load(&layout).unwrap().unwrap();
        assert!(saved.dir == Some(normalize(&to)) && saved.moving.is_none());
    }

    #[test]
    fn verification_catches_a_file_that_did_not_copy_completely() {
        let (layout, _cleanup) = fixture("verify");
        seed(&layout.default_dir);
        let to = sibling(&layout, "Verified");
        run(&layout, &mut planned(&to)).unwrap();
        // 复制完以后有文件短了一截：核对要能发现。
        fs::write(to.join("todo.txt"), "买").unwrap();
        let mut caught = None;
        for item in ITEMS {
            if let Err(error) = verify_tree(&layout.default_dir.join(item), &to.join(item)) {
                caught = Some(error.to_string());
            }
        }
        let caught = caught.unwrap();
        assert!(caught.contains("todo.txt"), "{caught}");
        fs::write(to.join("todo.txt"), "买牛奶\n").unwrap();
        for item in ITEMS {
            assert!(verify_tree(&layout.default_dir.join(item), &to.join(item)).is_ok());
        }
    }

    #[test]
    fn restoring_refuses_while_the_old_folder_still_holds_the_old_data() {
        let (layout, _cleanup) = fixture("restore");
        seed(&layout.default_dir);
        let to = sibling(&layout, "Moved");
        run(&layout, &mut planned(&to)).unwrap();
        // 旧数据还在默认目录里：不覆盖、不合并，这次更改取消，等用户清空以后再迁回。
        let mut state = load(&layout).unwrap().unwrap();
        state.moving = Some(Moving { phase: Phase::Plan, to: layout.default_dir.clone() });
        let failure = run(&layout, &mut state).unwrap_err();
        assert!(failure.contains("已取消这次更改") && failure.contains("旧数据"), "{failure}");
        assert!(state.moving.is_none(), "目标不合适时这次更改取消，下次启动不再试");
        assert_eq!(fs::read_to_string(layout.default_dir.join("todo.txt")).unwrap(), "买牛奶\n");
        assert!(to.join("todo.txt").is_file());
        // 用户清掉旧数据（这里模拟用户的操作）之后可以迁回；只留下说明文件也算清空。
        for name in entries(&layout.default_dir).unwrap() {
            if name != MARKER_FILE {
                let path = layout.default_dir.join(&name);
                if path.is_dir() {
                    fs::remove_dir_all(&path).unwrap();
                } else {
                    fs::remove_file(&path).unwrap();
                }
            }
        }
        assert!(holds_only_marker(&layout.default_dir));
        run(&layout, &mut State { dir: Some(to.clone()), ..planned(&layout.default_dir) }).unwrap();
        assert_eq!(fs::read_to_string(layout.default_dir.join("todo.txt")).unwrap(), "买牛奶\n");
        assert!(to.join("todo.txt").is_file(), "这次轮到自定义目录里的旧数据留着");
        let saved = load(&layout).unwrap().unwrap();
        assert_eq!(saved, State { previous: vec![normalize(&to)], ..State::new() });
        assert_eq!(moved_to(&to).as_deref(), Some(layout.default_dir.as_path()), "旧目录的说明指向默认目录");
        assert_eq!(moved_to(&layout.default_dir), None, "默认目录现在是当前目录，说明不指向别处");
        assert!(marker_valid(&layout.default_dir));
    }

    #[test]
    fn after_several_moves_the_default_folder_still_points_at_the_current_folder() {
        let (layout, _cleanup) = fixture("twice");
        seed(&layout.default_dir);
        let (first, second, third) = (
            sibling(&layout, "First"),
            sibling(&layout, "Second"),
            sibling(&layout, "Third"),
        );
        run(&layout, &mut planned(&first)).unwrap();
        run(&layout, &mut State { dir: Some(first.clone()), ..planned(&second) }).unwrap();
        // 每一处旧数据的说明都指向当前目录；当前目录自己的说明不指向别处。
        assert_eq!(moved_to(&layout.default_dir).as_deref(), Some(second.as_path()));
        assert_eq!(moved_to(&first).as_deref(), Some(second.as_path()));
        assert_eq!(moved_to(&second), None);
        // 位置记录丢失：找回的是当前目录，而不是第一次迁到的那个。更早的旧数据目录随记录一起丢了，
        // 只能重新记下默认目录这一处。
        fs::remove_file(layout.state_dir.join(STATE_FILE)).unwrap();
        let recovered = load(&layout).unwrap().unwrap();
        assert_eq!(recovered.dir, Some(normalize(&second)));
        assert_eq!(recovered.previous, vec![normalize(&layout.default_dir)]);
        // 默认目录被整个删掉以后又迁了一次：它会带着一份说明重新出现，这不算旧数据。
        save(&layout, &recovered).unwrap();
        fs::remove_dir_all(&layout.default_dir).unwrap();
        run(&layout, &mut State { dir: Some(second.clone()), ..planned(&third) }).unwrap();
        assert_eq!(moved_to(&layout.default_dir).as_deref(), Some(third.as_path()), "默认目录重新带着说明出现");
        let status = Status::read(Some(layout.clone()), false);
        assert_eq!(status.previous, vec![normalize(&second)]);
    }

    #[test]
    fn a_stale_note_in_the_default_folder_is_corrected() {
        let (layout, _cleanup) = fixture("pointer");
        seed(&layout.default_dir);
        let to = sibling(&layout, "Moved");
        fs::create_dir_all(&to).unwrap();
        write_marker(&to).unwrap();
        // 默认目录里的说明还指向一个过时的位置：改成当前目录。
        let outdated = sibling(&layout, "Outdated");
        fs::write(layout.default_dir.join(MARKER_FILE), note(&outdated)).unwrap();
        point_default_note_to(&layout, &normalize(&to));
        assert_eq!(moved_to(&layout.default_dir).as_deref(), Some(to.as_path()));
        assert!(!layout.state_dir.join(STATE_FILE).exists(), "只改说明，不改位置记录");
        // 默认目录被删掉：带着说明重新出现，不算旧数据。
        fs::remove_dir_all(&layout.default_dir).unwrap();
        point_default_note_to(&layout, &normalize(&to));
        assert_eq!(moved_to(&layout.default_dir).as_deref(), Some(to.as_path()));
        // 当前目录就是默认目录时不动它。
        point_default_note_to(&layout, &layout.default_dir);
        assert_eq!(moved_to(&layout.default_dir).as_deref(), Some(to.as_path()));
    }

    fn link_folder(link: &Path, target: &Path) -> bool {
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(target, link).is_ok() {
                return true;
            }
            // 没有开发者模式时用目录联接，它不需要额外权限。
            return std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .is_ok_and(|out| out.status.success());
        }
        #[cfg(not(windows))]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
    }

    #[test]
    fn folder_links_are_never_followed() {
        let (layout, _cleanup) = fixture("links");
        seed(&layout.default_dir);
        // 数据目录里有一个指向别处的目录链接，别处是别的软件的数据。
        let elsewhere = sibling(&layout, "Elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("别的软件的数据.txt"), "不能动").unwrap();
        let link = layout.default_dir.join("linked");
        assert!(link_folder(&link, &elsewhere), "这台机器上建不出目录链接");
        let intact = || fs::read_to_string(elsewhere.join("别的软件的数据.txt")).unwrap() == "不能动";
        let empty = sibling(&layout, "Empty");
        fs::create_dir_all(&empty).unwrap();
        // 选定时就拒绝：迁移要复制全部数据，而复制不进入链接。
        assert!(check_target(&layout, &[], &layout.default_dir, &empty, false).unwrap_err().contains("目录链接"));
        let to = sibling(&layout, "CopyTarget");
        let mut state = planned(&to);
        let failure = run(&layout, &mut state).unwrap_err();
        assert!(failure.contains("目录链接"), "{failure}");
        assert!(!to.exists(), "一个文件都不复制");
        assert!(layout.default_dir.join("settings.txt").is_file());
        assert!(intact());
        // 目标本身是目录链接时也不选，哪怕它指向的是一个空文件夹。
        fs::remove_dir_all(layout.default_dir.join("linked")).unwrap();
        assert!(intact(), "删掉的是链接本身");
        let shortcut = sibling(&layout, "Shortcut");
        assert!(link_folder(&shortcut, &empty));
        assert!(check_target(&layout, &[], &layout.default_dir, &shortcut, false).unwrap_err().contains("目录链接"));
    }

    #[test]
    fn custom_folder_without_marker_is_neither_moved() {
        let (layout, _cleanup) = fixture("marker");
        let custom = sibling(&layout, "LooksLikeData");
        seed(&custom);
        let to = sibling(&layout, "Next");
        let mut state = State { dir: Some(custom.clone()), ..planned(&to) };
        let failure = run(&layout, &mut state).unwrap_err();
        assert!(failure.contains("说明文件"), "{failure}");
        assert!(custom.join("settings.txt").is_file() && !to.exists(), "无法确认属于岛仔的目录原样不动");
        // 系统位置即使带着说明文件也不认。
        let system = sibling(&layout, "Windows").join("Other");
        fs::create_dir_all(&system).unwrap();
        write_marker(&system).unwrap();
        let mut state = State { dir: Some(system.clone()), ..planned(&to) };
        assert!(run(&layout, &mut state).unwrap_err().contains("不能用作数据目录"));
        assert!(system.join(MARKER_FILE).is_file() && !to.exists(), "系统位置里的东西原样不动");
        // 带上说明文件才认；被编辑器改动过（开头多了字节序标记）的也认。
        fs::write(custom.join(MARKER_FILE), format!("\u{feff}{MARKER}")).unwrap();
        let mut state = State { dir: Some(custom.clone()), ..planned(&to) };
        run(&layout, &mut state).unwrap();
        assert!(to.join("settings.txt").is_file());
    }

    #[test]
    fn cancel_changes_as_little_as_possible() {
        let (layout, _cleanup) = fixture("cancel");
        seed(&layout.default_dir);
        // 刚选定目标：什么都没动过。
        let mut state = planned(&sibling(&layout, "Plan"));
        assert!(cancel_move(&layout, &mut state).unwrap().is_empty());
        assert_eq!(load(&layout).unwrap().unwrap(), State::new());
        // 复制到一半：目标里的文件不替用户删除，只在提示里说明位置。
        let to = sibling(&layout, "Half");
        seed(&to);
        let mut state = copying(&to);
        let notes = cancel_move(&layout, &mut state).unwrap();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains(&to.display().to_string()), "{}", notes[0]);
        assert!(to.join("settings.txt").is_file(), "复制到一半的文件留在目标里");
        assert!(layout.default_dir.join("settings.txt").is_file());
        assert_eq!(load(&layout).unwrap().unwrap(), State::new());
    }

    #[test]
    fn planning_and_cancelling_change_the_record_without_touching_data() {
        let (layout, _cleanup) = fixture("plan");
        seed(&layout.default_dir);
        let to = sibling(&layout, "Next");
        fs::create_dir_all(&to).unwrap();
        // 用着默认目录时没有可恢复的东西。
        assert!(check_in(&layout, None).unwrap_err().contains("已经在使用默认数据目录"));
        assert!(plan_in(&layout, None).is_err());
        // 目标不合适，选定时就拒绝，记录不变。
        let taken = sibling(&layout, "Taken");
        fs::create_dir_all(&taken).unwrap();
        fs::write(taken.join("别人的.txt"), "x").unwrap();
        assert!(check_in(&layout, Some(&taken)).unwrap_err().contains("不是空的"));
        assert!(plan_in(&layout, Some(&taken)).is_err());
        assert_eq!(load(&layout).unwrap(), None, "被拒绝的更改不写记录");
        // 选定空文件夹：只记下计划，不动任何文件。
        assert!(check_in(&layout, Some(&to)).is_ok());
        assert_eq!(plan_in(&layout, Some(&to)).unwrap(), normalize(&to));
        let saved = load(&layout).unwrap().unwrap();
        assert_eq!(saved.moving.as_ref().map(|moving| (moving.phase, moving.to.clone())), Some((Phase::Plan, normalize(&to))));
        assert!(saved.dir.is_none());
        assert!(layout.default_dir.join("settings.txt").is_file() && !to.join("settings.txt").exists());
        // 有还没完成的更改时不能再安排，但可以取消。
        assert!(check_in(&layout, Some(&to)).unwrap_err().contains("上一次更改"));
        assert!(check_in(&layout, None).unwrap_err().contains("上一次更改"));
        assert!(cancel_in(&layout).unwrap().is_empty());
        assert_eq!(load(&layout).unwrap().unwrap(), State::new());
        assert!(layout.default_dir.join("settings.txt").is_file());
    }

    #[test]
    fn status_lists_leftover_folders_until_the_user_clears_them() {
        let (layout, _cleanup) = fixture("status");
        seed(&layout.default_dir);
        let status = Status::read(Some(layout.clone()), false);
        assert!(status.is_default() && !status.env_override && status.moving.is_none() && status.previous.is_empty());
        // 环境变量生效时不看位置记录，也不能在这里更改。
        let forced = Status::read(Some(layout.clone()), true);
        assert!(forced.env_override && forced.moving.is_none() && forced.previous.is_empty());
        save(&layout, &State { dir: Some(sibling(&layout, "Ignored")), ..State::new() }).unwrap();
        assert!(Status::read(Some(layout.clone()), true).env_override);
        let custom = sibling(&layout, "Custom");
        let (to, gone, cleared) =
            (sibling(&layout, "Next"), sibling(&layout, "Gone"), sibling(&layout, "Cleared"));
        fs::create_dir_all(&cleared).unwrap();
        save(
            &layout,
            &State {
                dir: Some(custom.clone()),
                moving: Some(Moving { phase: Phase::Copy, to: to.clone() }),
                // 还留着数据的列出；已经删除或清空的不再提示；和当前目录相同的也不列。
                previous: vec![layout.default_dir.clone(), gone, cleared, custom.clone()],
                ..State::new()
            },
        )
        .unwrap();
        set_last_error(Some("目标磁盘空间不够".into()));
        let status = Status::read(Some(layout.clone()), false);
        assert!(!status.is_default() && !status.env_override && status.can_cancel());
        assert_eq!(status.dir, custom);
        assert_eq!(status.default_dir, layout.default_dir);
        assert_eq!(status.moving.as_ref().map(|moving| moving.to.clone()), Some(to));
        assert_eq!(status.last_error.as_deref(), Some("目标磁盘空间不够"));
        assert_eq!(status.previous, vec![layout.default_dir.clone()]);
        set_last_error(None);
    }

    /// 真实的跨盘迁移：从系统临时目录迁到另一个盘，再迁回去。旧数据都留在原处。
    /// 运行：`DAOZAI_TEST_OTHER_DRIVE=另一个盘上的空目录 cargo test cross_volume_move -- --ignored`。
    #[test]
    #[ignore = "按需验证真实的跨盘迁移：DAOZAI_TEST_OTHER_DRIVE=另一个盘上的目录"]
    fn cross_volume_move_copies_verifies_and_keeps_the_old_data() {
        use std::io::Write;
        let other = PathBuf::from(std::env::var_os("DAOZAI_TEST_OTHER_DRIVE").expect("需要指定另一个盘上的目录"));
        let (layout, _cleanup) = fixture("cross-volume");
        seed(&layout.default_dir);
        // 足够多的数据，让复制花上一点时间、进度窗来得及显示：一个大文件加上很多小的歌词缓存文件。
        let block = vec![7u8; 4 * 1024 * 1024];
        let mut big = fs::File::create(layout.default_dir.join("lyrics-cache.bin")).unwrap();
        for _ in 0..64 {
            big.write_all(&block).unwrap();
        }
        drop(big);
        let cache = layout.default_dir.join("lyrics");
        fs::create_dir_all(&cache).unwrap();
        let small = vec![9u8; 64 * 1024];
        for index in 0..3000 {
            fs::write(cache.join(format!("{index}.lrc")), &small).unwrap();
        }
        assert!(!same_volume(&layout.default_dir, &other), "这个用例需要两个不同的盘");
        let to = other.join("DaozaiData");
        // 上次没有跑完时留下的副本。
        let _ = fs::remove_dir_all(&to);
        fs::create_dir_all(&to).unwrap();
        assert_eq!(place(&to), Place::Empty);
        run_pending(&layout, &mut planned(&to), progress_for(&to).as_mut()).unwrap();
        assert_eq!(fs::metadata(to.join("lyrics-cache.bin")).unwrap().len() as usize, 64 * block.len());
        assert_eq!(fs::read_dir(to.join("lyrics")).unwrap().count(), 3000);
        assert!(to.join("local-plugins").join("example.todo").join("data.json").is_file());
        assert!(marker_valid(&to));
        // 岛仔不删除旧数据：默认目录里的东西一样不少，位置记在记录里。
        assert_eq!(fs::read_dir(layout.default_dir.join("lyrics")).unwrap().count(), 3000);
        assert_eq!(fs::read_to_string(layout.default_dir.join("todo.txt")).unwrap(), "买牛奶\n");
        let saved = load(&layout).unwrap().unwrap();
        assert_eq!(saved, State { dir: Some(normalize(&to)), previous: vec![normalize(&layout.default_dir)], ..State::new() });
        // 默认目录里还留着旧数据时不能迁回，提示用户先自己清空。沿用第一次迁移留下的记录。
        let mut back = load(&layout).unwrap().unwrap();
        back.moving = Some(Moving { phase: Phase::Plan, to: layout.default_dir.clone() });
        let failure = run(&layout, &mut back).unwrap_err();
        assert!(failure.contains("旧数据"), "{failure}");
        assert!(layout.default_dir.join("todo.txt").is_file() && to.join("todo.txt").is_file(), "哪里的数据都没有动");
        // 用户清空旧数据之后（这里模拟用户的操作），可以迁回。
        fs::remove_dir_all(&layout.default_dir).unwrap();
        run(&layout, &mut State { dir: Some(to.clone()), ..planned(&layout.default_dir) }).unwrap();
        assert_eq!(fs::read_dir(layout.default_dir.join("lyrics")).unwrap().count(), 3000);
        assert!(layout.default_dir.join("lyrics-cache.bin").is_file());
        assert!(to.join("todo.txt").is_file(), "迁回同样是复制，这次轮到自定义目录里的旧数据留着");
        let saved = load(&layout).unwrap().unwrap();
        assert_eq!(saved, State { previous: vec![normalize(&to)], ..State::new() });
        // 用例自己的临时数据。
        fs::remove_dir_all(&to).unwrap();
        let _ = fs::remove_dir(&other);
    }

    /// 复制进度窗能正常显示和关闭。会弹窗。
    #[test]
    #[cfg(windows)]
    #[ignore = "按需验证复制进度窗（会弹窗）"]
    fn progress_window_opens_after_a_short_delay_and_closes() {
        let mut progress = CopyProgress::new(Path::new(r"D:\DaozaiData"));
        progress.start(100);
        progress.copied(1);
        assert!(progress.dialog.is_none(), "数据很快复制完时不弹窗");
        std::thread::sleep(Duration::from_millis(600));
        progress.copied(1);
        assert!(progress.dialog.is_some(), "复制超过一会儿后显示进度窗");
        std::thread::sleep(Duration::from_millis(1500));
        progress.finish();
        assert!(progress.dialog.is_none() && !progress.com, "关闭窗口并释放 COM");
    }
}
