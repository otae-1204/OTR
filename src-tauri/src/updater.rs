//! 应用内更新:查 GitHub 最新 Release → 下载 → 换掉自己 → 重启。
//!
//! 换程序有两条路,由当前程序是怎么装上的决定:
//! - 便携版:Windows 允许给正在运行的 exe 改名。旧的改名让位、新的放进来,失败就改回去,
//!   全程不用退出,出错能直接显示在界面上。
//! - 安装版:要走安装器才能连「应用和功能」里的版本号一起更新。安装器会结束正在运行的
//!   OTR,所以由一个改了名的自身副本(`run_helper`)等主程序退出、执行安装、再把程序打开。
//!
//! 只碰程序文件和 `<数据目录>/updates/`,不碰数据库、设置和主题。
//!
//! 校验的局限:SHA-256 和安装包来自同一个 Release,只能发现下载损坏或不完整,
//! 防不了 Release 本身被人替换。要防那个得给安装包签名并在应用里内置公钥。

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter, Manager};

use crate::limits::http;
use crate::lock;

const RELEASES: &str = "https://github.com/otae-1204/OTR/releases";
const LATEST_API: &str = "https://api.github.com/repos/otae-1204/OTR/releases/latest";
const HELPER_ARG: &str = "--apply-update";
/// 便携包里程序的名字,见 `scripts/build-portable.ps1`
const EXE_IN_ZIP: &str = "OTR.exe";
/// 更新说明最多留这么多字节,正常的只有几 KB
const MAX_NOTES: usize = 32 * 1024;

type Version = [u64; 3];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Installer,
    Portable,
}

/// 一个可以直接安装的包。下载地址和校验值只从这里取,前端传不进来。
#[derive(Clone, Debug, PartialEq)]
struct Package {
    kind: Kind,
    name: String,
    url: String,
    size: u64,
    sha256: String,
}

struct Latest {
    version: Version,
    package: Option<Package>,
    notes: Option<String>,
}

#[derive(Default)]
pub struct Updater {
    package: Mutex<Option<Package>>,
    busy: AtomicBool,
    /// 安装版的失败发生在主程序退出之后,只能等重新打开时再告诉用户
    last_error: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    pub latest_version: String,
    pub has_update: bool,
    /// 这台机器能不能点一下就装好;不能就只给下载页
    pub can_install: bool,
    pub last_error: Option<String>,
    /// 新版本的更新说明,Markdown 原文
    pub notes: Option<String>,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase", tag = "stage")]
enum Progress {
    Downloading { downloaded: u64, total: u64 },
    Installing,
}

/// 上一次更新的结果,重启前写下、重启后读走
#[derive(Serialize, Deserialize)]
struct Outcome {
    error: Option<String>,
}

// ---------- 检测 ----------

pub fn check(app: &AppHandle) -> Result<UpdateInfo, String> {
    let current = parse_version(&app.package_info().version.to_string())
        .ok_or("读不出当前版本号")?;
    let kind = current_exe(app).ok().and_then(|exe| installable_kind(&exe));
    let latest = fetch_latest(kind)?;
    let has_update = latest.version > current;
    let package = latest.package.filter(|_| has_update);
    let state = app.state::<Updater>();
    let info = UpdateInfo {
        latest_version: latest.version.map(|n| n.to_string()).join("."),
        has_update,
        can_install: package.is_some(),
        last_error: state.last_error.clone().filter(|_| has_update),
        notes: latest.notes.filter(|_| has_update),
    };
    *lock(&state.package) = package;
    Ok(info)
}

/// 版本号只认已经发布的 Release。`main` 上的版本号会先于安装包推上去,拿它判断就会
/// 提示一个还没有包可下的版本。
fn fetch_latest(kind: Option<Kind>) -> Result<Latest, String> {
    let release = http::fetch_json(|agent| {
        agent
            .get(LATEST_API)
            .set("User-Agent", "OTR")
            .set("Accept", "application/vnd.github+json")
            .call()
    });
    if let Some(found) = release.as_ref().ok().and_then(|r| read_release(r, kind)) {
        return Ok(found);
    }
    // API 对未登录请求按 IP 限次,共用出口时容易用完;网页地址的跳转里也有版本号,
    // 但没有大小、校验值和更新说明,所以只能提示、不能直接安装。
    let location = http::redirect_target(&format!("{RELEASES}/latest"))
        .map_err(|e| {
            eprintln!("[otr] 检测更新失败: {}", e.message());
            match e.status() {
                Some(code) => format!("GitHub 没有正常响应(http {code})"),
                None => "连不上 GitHub,请检查网络".to_string(),
            }
        })?;
    location
        .rsplit_once("/releases/tag/")
        .and_then(|(_, tag)| parse_version(tag))
        .map(|version| Latest {
            version,
            package: None,
            notes: None,
        })
        .ok_or_else(|| "GitHub 没有返回版本号".to_string())
}

fn read_release(release: &Value, kind: Option<Kind>) -> Option<Latest> {
    let version = parse_version(release["tag_name"].as_str()?)?;
    let package = kind.and_then(|kind| {
        release["assets"]
            .as_array()?
            .iter()
            .find_map(|asset| read_package(asset, kind, version))
    });
    Some(Latest {
        version,
        package,
        notes: read_notes(release),
    })
}

fn read_notes(release: &Value) -> Option<String> {
    let body = release["body"].as_str()?.trim();
    if body.len() <= MAX_NOTES {
        return (!body.is_empty()).then(|| body.to_string());
    }
    // 截在整行上,免得留下半个字或半截标记
    let mut end = MAX_NOTES;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    let head = &body[..end];
    let head = head.rsplit_once('\n').map_or(head, |(lines, _)| lines);
    Some(format!("{}\n\n……", head.trim_end()))
}

/// 名字、地址、大小、校验值有一样对不上就不装,只给下载页
fn read_package(asset: &Value, kind: Kind, [a, b, c]: Version) -> Option<Package> {
    let name = match kind {
        Kind::Installer => format!("OTR_{a}.{b}.{c}_x64-setup.exe"),
        Kind::Portable => format!("OTR_{a}.{b}.{c}_x64-portable.zip"),
    };
    let url = asset["browser_download_url"].as_str()?;
    let sha256 = asset["digest"].as_str()?.strip_prefix("sha256:")?;
    let ok = asset["name"].as_str() == Some(name.as_str())
        && url.starts_with(&format!("{RELEASES}/download/"))
        && sha256.len() == 64;
    ok.then(|| Package {
        kind,
        name,
        url: url.to_string(),
        size: asset["size"].as_u64().unwrap_or(0),
        sha256: sha256.to_ascii_lowercase(),
    })
}

fn parse_version(text: &str) -> Option<Version> {
    let mut parts = text.trim().trim_start_matches(['v', 'V']).split('.');
    let mut next = || parts.next()?.parse().ok();
    let version = [next()?, next()?, next()?];
    parts.next().is_none().then_some(version)
}

fn current_exe(app: &AppHandle) -> Result<PathBuf, String> {
    // Tauri 在 Windows 上给的是 `\\?\C:\…`。安装器会把收到的目录原样登记成安装位置
    tauri::process::current_binary(&app.env())
        .map(|exe| dunce::simplified(&exe).to_path_buf())
        .map_err(|e| format!("找不到程序位置:{e}"))
}

fn installable_kind(exe: &Path) -> Option<Kind> {
    // Release 里只有 Windows x64 的包;调试版不能被正式版覆盖
    if !cfg!(all(windows, target_arch = "x86_64")) || cfg!(debug_assertions) {
        return None;
    }
    let from_installer = tauri::utils::platform::bundle_type()
        == Some(tauri::utils::config::BundleType::Nsis);
    classify(exe, from_installer)
}

/// `from_installer` 是打包时写进程序里的标记。光看旁边有没有 `uninstall.exe` 不够:
/// 便携版放进别的软件的目录时,安装器会把人家的卸载程序覆盖掉。
fn classify(exe: &Path, from_installer: bool) -> Option<Kind> {
    if !from_installer || !exe.with_file_name("uninstall.exe").is_file() {
        return Some(Kind::Portable);
    }
    // 安装器只会写 otr.exe,用户改过名的话装完打开的还是旧的
    exe.file_name()?
        .eq_ignore_ascii_case("otr.exe")
        .then_some(Kind::Installer)
}

/// 用系统浏览器打开下载页
pub fn open_releases() -> Result<(), String> {
    let url = format!("{RELEASES}/latest");
    let mut cmd = if cfg!(windows) {
        let mut cmd = Command::new("rundll32");
        cmd.arg("url.dll,FileProtocolHandler");
        cmd
    } else if cfg!(target_os = "macos") {
        Command::new("open")
    } else {
        Command::new("xdg-open")
    };
    cmd.arg(url)
        .spawn()
        .map(drop)
        .map_err(|e| format!("打不开浏览器:{e}"))
}

// ---------- 安装 ----------

/// 成功时程序随即退出或重启;返回错误时旧版原样在运行。
pub fn install(app: &AppHandle) -> Result<(), String> {
    let state = app.state::<Updater>();
    let busy = Busy::enter(&state.busy).ok_or("正在更新")?;
    let package = lock(&state.package).clone().ok_or("没有可以安装的更新")?;
    let exe = current_exe(app)?;
    let dir = updates_dir(app)?;
    let result = install_package(app, &package, &exe, &dir);
    if result.is_err() {
        remove_leftovers(&exe, &dir);
    } else {
        // 程序正在退出,这期间不再接受第二次更新
        std::mem::forget(busy);
    }
    result
}

fn install_package(
    app: &AppHandle,
    package: &Package,
    exe: &Path,
    dir: &Path,
) -> Result<(), String> {
    let incoming = sibling(exe, ".update-new");
    // 先确认换得了再下载
    File::create(&incoming)
        .map_err(|e| format!("程序所在的文件夹不能写入,请到下载页手动更新({e})"))?;
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir).map_err(|e| format!("建不了下载目录:{e}"))?;
    let file = dir.join(&package.name);
    let report = |p: Progress| {
        let _ = app.emit("update://progress", p);
    };
    download(package, &file, &http::attempts(), &report)?;
    report(Progress::Installing);
    match package.kind {
        Kind::Portable => {
            extract_exe(&file, &incoming)?;
            swap_exe(exe, &incoming)?;
            write_outcome(dir, None);
            app.request_restart();
        }
        Kind::Installer => {
            let _ = fs::remove_file(&incoming);
            start_helper(exe, &file, dir)?;
            app.exit(0);
        }
    }
    Ok(())
}

struct Busy<'a>(&'a AtomicBool);

impl<'a> Busy<'a> {
    fn enter(flag: &'a AtomicBool) -> Option<Self> {
        (!flag.swap(true, Ordering::SeqCst)).then_some(Self(flag))
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn updates_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_data_dir()
        .map(|d| d.join("updates"))
        .map_err(|e| format!("找不到数据目录:{e}"))
}

/// 和程序放在同一个文件夹:改名只在同一个盘里才是一步完成的
fn sibling(exe: &Path, suffix: &str) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    exe.with_file_name(name)
}

/// 每条线路从头下一遍,前一条中途断了也能换下一条
fn download(
    package: &Package,
    to: &Path,
    routes: &[Option<String>],
    report: &dyn Fn(Progress),
) -> Result<(), String> {
    let mut last = String::new();
    for proxy in routes {
        match download_via(package, to, proxy.as_deref(), report) {
            Ok(()) => return Ok(()),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// 网络库给的原因是英文的,留在日志里
fn interrupted(e: &dyn std::fmt::Display) -> String {
    eprintln!("[otr] 下载更新中断: {e}");
    "下载没有完成,网络断开了".into()
}

fn download_via(
    package: &Package,
    to: &Path,
    proxy: Option<&str>,
    report: &dyn Fn(Progress),
) -> Result<(), String> {
    let total = package.size;
    let response = http::download_agent(proxy)
        .get(&package.url)
        .set("User-Agent", "OTR")
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(code, _) => format!("下载失败:http {code}"),
            ureq::Error::Transport(e) => interrupted(&e),
        })?;
    // 多读一个字节就足以发现大小不对,不会被一个没完没了的响应写满磁盘
    let mut body = response.into_reader().take(total + 1);
    let mut file = File::create(to).map_err(|e| format!("写不了安装包:{e}"))?;
    let mut hash = Sha256::new();
    let mut buf = vec![0; 64 * 1024];
    let mut downloaded = 0;
    let mut reported: Option<Instant> = None;
    loop {
        if reported.is_none_or(|t| t.elapsed() >= Duration::from_millis(100)) {
            reported = Some(Instant::now());
            report(Progress::Downloading { downloaded, total });
        }
        let n = body.read(&mut buf).map_err(|e| interrupted(&e))?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        file.write_all(&buf[..n])
            .map_err(|e| format!("写不了安装包:{e}"))?;
        downloaded += n as u64;
    }
    let sha256: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if downloaded != total || sha256 != package.sha256 {
        return Err("下载的文件不完整或已损坏".into());
    }
    Ok(())
}

fn extract_exe(zip: &Path, to: &Path) -> Result<(), String> {
    let bad = |e: &dyn std::fmt::Display| format!("更新包解不开:{e}");
    let mut archive = zip::ZipArchive::new(File::open(zip).map_err(|e| bad(&e))?)
        .map_err(|e| bad(&e))?;
    let mut entry = archive.by_name(EXE_IN_ZIP).map_err(|e| bad(&e))?;
    let mut out = File::create(to).map_err(|e| bad(&e))?;
    std::io::copy(&mut entry, &mut out).map_err(|e| bad(&e))?;
    Ok(())
}

fn swap_exe(exe: &Path, incoming: &Path) -> Result<(), String> {
    let old = sibling(exe, ".update-old");
    fs::rename(exe, &old).map_err(|e| format!("换不了程序文件:{e}"))?;
    if let Err(e) = fs::rename(incoming, exe) {
        return Err(match restore(&old, exe) {
            Ok(()) => format!("换不了程序文件:{e}"),
            Err(_) => format!("换不了程序文件:{e}。旧版保存在 {}", old.display()),
        });
    }
    Ok(())
}

/// 多试几次:杀毒软件可能正扫着刚写过的文件,过一会儿才放手
fn restore(old: &Path, exe: &Path) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match fs::rename(old, exe) {
            Err(_) if tries < 10 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(300));
            }
            done => return done,
        }
    }
}

// ---------- 安装版的帮手进程 ----------

#[derive(Serialize, Deserialize)]
struct Job {
    exe: PathBuf,
    installer: PathBuf,
    updates: PathBuf,
}

fn start_helper(exe: &Path, installer: &Path, dir: &Path) -> Result<(), String> {
    let fail = |e: std::io::Error| format!("启动不了安装程序:{e}");
    // 换个名字的副本:安装器按 otr.exe 这个名字结束进程,也要能覆盖原来的文件
    let helper = dir.join("otr-update-helper.exe");
    fs::copy(exe, &helper).map_err(fail)?;
    let job = serde_json::to_vec(&Job {
        exe: exe.into(),
        installer: installer.into(),
        updates: dir.into(),
    })
    .map_err(|e| format!("启动不了安装程序:{e}"))?;
    let mut child = Command::new(&helper)
        .arg(HELPER_ARG)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(fail)?;
    let mut pipe = child.stdin.take().ok_or("启动不了安装程序")?;
    pipe.write_all(&job).map_err(fail)?;
    // 管道一直开到本进程退出,帮手读到结尾就知道可以动手了
    std::mem::forget(pipe);
    Ok(())
}

/// 程序入口先问这里。返回 true 表示本进程是来装更新的,已经做完,不用再开窗口。
pub fn run_helper() -> bool {
    if std::env::args_os().nth(1).is_none_or(|a| a != HELPER_ARG) {
        return false;
    }
    let mut text = String::new();
    let job = std::io::stdin()
        .read_to_string(&mut text)
        .ok()
        .and_then(|_| serde_json::from_str::<Job>(&text).ok());
    let Some(job) = job else {
        return true;
    };
    let result = replace_with_installer(&job.exe, || run_installer(&job.installer, &job.exe));
    write_outcome(&job.updates, result.err());
    let mut app = Command::new(&job.exe);
    if let Some(dir) = job.exe.parent() {
        app.current_dir(dir);
    }
    if let Err(e) = app.stdin(Stdio::null()).spawn() {
        eprintln!("[otr] 更新后打不开程序: {e}");
    }
    true
}

fn run_installer(installer: &Path, exe: &Path) -> std::io::Result<bool> {
    let mut cmd = Command::new(installer);
    // /UPDATE:不重建用户已经删掉的快捷方式
    cmd.args(["/S", "/UPDATE"]);
    #[cfg(windows)]
    if let Some(dir) = exe.parent() {
        use std::os::windows::process::CommandExt;
        // NSIS 要求 /D 放最后,而且路径带空格也不能加引号
        cmd.raw_arg(format!("/D={}", dir.display()));
    }
    #[cfg(not(windows))]
    let _ = exe;
    Ok(cmd.status()?.success())
}

/// 安装器静默运行时,写不进文件也会报成功,所以以程序文件真的变了为准
fn replace_with_installer(
    exe: &Path,
    install: impl FnOnce() -> std::io::Result<bool>,
) -> Result<(), String> {
    let old = sibling(exe, ".update-old");
    fs::copy(exe, &old).map_err(|e| format!("备份不了旧版:{e}"))?;
    let finished = install();
    let replaced = exe.is_file() && !same_file(exe, &old);
    match finished {
        Ok(true) if replaced => return Ok(()),
        _ if exe.is_file() && !replaced => {
            let _ = fs::remove_file(&old);
        }
        // 装到一半:程序没了或者只写了一部分
        _ => restore(&old, exe)
            .map_err(|e| format!("安装没有完成,旧版保存在 {}({e})", old.display()))?,
    }
    Err(match finished {
        Err(e) => format!("安装程序打不开:{e}"),
        Ok(_) => "安装没有完成,仍是原来的版本".into(),
    })
}

fn same_file(a: &Path, b: &Path) -> bool {
    matches!((fs::read(a), fs::read(b)), (Ok(a), Ok(b)) if a == b)
}

// ---------- 重启之后 ----------

fn write_outcome(dir: &Path, error: Option<String>) {
    if let Ok(text) = serde_json::to_vec(&Outcome { error }) {
        let _ = fs::write(dir.join("outcome.json"), text);
    }
}

fn take_outcome(dir: &Path) -> Option<Outcome> {
    let path = dir.join("outcome.json");
    let text = fs::read(&path).ok()?;
    let _ = fs::remove_file(&path);
    serde_json::from_slice(&text).ok()
}

/// 启动时调用。返回 true 表示这次是更新完自己重启的:用户刚点过更新,窗口要显示出来,
/// 不管有没有设启动最小化。
pub fn setup(app: &AppHandle) -> bool {
    let dir = updates_dir(app).ok();
    let outcome = dir.as_deref().and_then(take_outcome);
    let restarted = outcome.is_some();
    app.manage(Updater {
        last_error: outcome.and_then(|o| o.error),
        ..Default::default()
    });
    if let (Some(dir), Ok(exe)) = (dir, current_exe(app)) {
        let app = app.clone();
        std::thread::spawn(move || {
            // 等帮手进程退出;新版要是一启动就崩,旧版也还留在旁边
            std::thread::sleep(Duration::from_secs(5));
            if let Some(_busy) = Busy::enter(&app.state::<Updater>().busy) {
                remove_leftovers(&exe, &dir);
            }
        });
    }
    restarted
}

fn remove_leftovers(exe: &Path, dir: &Path) {
    let _ = fs::remove_file(sibling(exe, ".update-new"));
    // 程序本身不在时,旁边的旧版是唯一能用的一份
    if exe.is_file() {
        let _ = fs::remove_file(sibling(exe, ".update-old"));
    }
    let _ = fs::remove_dir_all(dir);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("otr-update-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self, name: &str, text: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, text).unwrap();
            path
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    fn sha256(data: &[u8]) -> String {
        Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
    }

    fn asset(name: &str) -> Value {
        json!({
            "name": name,
            "size": 10,
            "digest": format!("sha256:{}", "a".repeat(64)),
            "browser_download_url": format!("{RELEASES}/download/v0.4.2/{name}"),
        })
    }

    fn release(assets: Vec<Value>) -> Value {
        json!({ "tag_name": "v0.4.2", "assets": assets })
    }

    #[test]
    fn versions_compare_by_number() {
        let v = |s| parse_version(s).unwrap();
        assert!(v("0.10.0") > v("0.9.9"));
        assert!(v("v1.0.0") > v("0.99.0"));
        assert_eq!(v("v0.4.1"), v("0.4.1"));
        for bad in ["", "0.4", "0.4.1.2", "0.4.2-beta", "latest"] {
            assert_eq!(parse_version(bad), None, "{bad}");
        }
    }

    #[test]
    fn each_kind_picks_its_own_asset() {
        let r = release(vec![
            asset("OTR_0.4.2_x64-portable.zip"),
            asset("OTR_0.4.2_x64-setup.exe"),
        ]);
        let name = |kind| read_release(&r, kind).unwrap().package.map(|p| p.name);
        assert_eq!(name(Some(Kind::Installer)).as_deref(), Some("OTR_0.4.2_x64-setup.exe"));
        assert_eq!(name(Some(Kind::Portable)).as_deref(), Some("OTR_0.4.2_x64-portable.zip"));
        assert_eq!(name(None), None);
    }

    /// 版本号照报,但没有能放心安装的包时不能给「立即更新」
    #[test]
    fn an_untrusted_or_missing_asset_is_not_installable() {
        let name = "OTR_0.4.2_x64-setup.exe";
        let with = |key: &str, value: Value| {
            let mut a = asset(name);
            a[key] = value;
            a
        };
        for assets in [
            vec![],
            vec![asset("OTR_0.4.1_x64-setup.exe")],
            vec![with("digest", Value::Null)],
            vec![with("digest", json!("sha256:abc"))],
            vec![with("browser_download_url", json!("https://example.com/x.exe"))],
        ] {
            let found = read_release(&release(assets.clone()), Some(Kind::Installer));
            let found = found.map(|r| (r.version, r.package));
            assert_eq!(found, Some(([0, 4, 2], None)), "{assets:?}");
        }
    }

    #[test]
    fn release_notes_are_kept_unless_blank() {
        let notes = |body: Value| {
            let mut r = release(vec![]);
            r["body"] = body;
            read_release(&r, None).unwrap().notes
        };
        assert_eq!(notes(json!("\r\n### 新增\r\n- 甲\r\n")).as_deref(), Some("### 新增\r\n- 甲"));
        assert_eq!(notes(json!(" \r\n ")), None);
        assert_eq!(notes(Value::Null), None);
        assert_eq!(read_release(&release(vec![]), None).unwrap().notes, None);
    }

    #[test]
    fn an_uninstaller_from_another_program_does_not_make_it_the_installed_version() {
        let dir = Dir::new("kind");
        let exe = dir.file("otr.exe", "");
        assert_eq!(classify(&exe, true), Some(Kind::Portable));
        dir.file("uninstall.exe", "");
        assert_eq!(classify(&exe, true), Some(Kind::Installer));
        assert_eq!(classify(&exe, false), Some(Kind::Portable));
        assert_eq!(classify(&dir.file("radar.exe", ""), true), None);
    }

    /// 本机起一个只回一份内容的下载服务
    fn serve(body: &'static [u8]) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/p", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let _ = stream.read(&mut [0; 4096]);
                let _ = write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
                let _ = stream.write_all(body);
            }
        });
        url
    }

    #[test]
    fn only_the_exact_file_passes_the_download_check() {
        let dir = Dir::new("download");
        let to = dir.0.join("p");
        let get = |body: &'static [u8]| {
            let package = Package {
                kind: Kind::Portable,
                name: "p".into(),
                url: serve(body),
                size: 5,
                sha256: sha256(b"hello"),
            };
            download(&package, &to, &[None], &|_| ())
        };
        assert_eq!(get(b"hello"), Ok(()));
        assert_eq!(read(&to), "hello");
        assert!(get(b"hellO").is_err(), "内容不同");
        assert!(get(b"hell").is_err(), "没下完");
        assert!(get(b"hello!").is_err(), "多出来的");
    }

    #[test]
    fn a_dead_route_falls_through_to_the_next() {
        let dir = Dir::new("routes");
        let package = Package {
            kind: Kind::Portable,
            name: "p".into(),
            url: serve(b"hello"),
            size: 5,
            sha256: sha256(b"hello"),
        };
        let routes = [Some("http://127.0.0.1:1".to_string()), None];
        assert_eq!(download(&package, &dir.0.join("p"), &routes, &|_| ()), Ok(()));
    }

    #[test]
    fn the_program_is_taken_out_of_the_portable_zip() {
        let dir = Dir::new("zip");
        let zip_with = |name: &str| {
            let path = dir.0.join("p.zip");
            let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
            zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(b"new").unwrap();
            zip.finish().unwrap();
            path
        };
        let to = dir.0.join("out");
        assert_eq!(extract_exe(&zip_with("OTR.exe"), &to), Ok(()));
        assert_eq!(read(&to), "new");
        assert!(extract_exe(&zip_with("other.exe"), &to).is_err());
    }

    #[test]
    fn a_failed_swap_puts_the_old_program_back() {
        let dir = Dir::new("swap");
        let exe = dir.file("我的 OTR.exe", "old");
        assert!(swap_exe(&exe, &dir.0.join("missing")).is_err());
        assert_eq!(read(&exe), "old");
        let incoming = dir.file("incoming", "new");
        assert_eq!(swap_exe(&exe, &incoming), Ok(()));
        assert_eq!(read(&exe), "new");
        assert_eq!(read(&sibling(&exe, ".update-old")), "old");
    }

    #[test]
    fn a_failed_installer_leaves_a_working_program() {
        let dir = Dir::new("installer");
        let exe = dir.file("otr.exe", "old");
        let write = |text: &'static str| move |exe: &Path| fs::write(exe, text).map(|_| true);
        type Step = Box<dyn Fn(&Path) -> std::io::Result<bool>>;
        let failures: Vec<(&str, Step)> = vec![
            ("打不开", Box::new(|_: &Path| Err(std::io::ErrorKind::NotFound.into()))),
            ("报失败", Box::new(|_: &Path| Ok(false))),
            ("报成功但没换", Box::new(|_: &Path| Ok(true))),
            ("写了一半", Box::new(|p: &Path| fs::write(p, "ne").map(|_| false))),
            ("删了没写", Box::new(|p: &Path| fs::remove_file(p).map(|_| true))),
        ];
        for (name, step) in failures {
            assert!(replace_with_installer(&exe, || step(&exe)).is_err(), "{name}");
            assert_eq!(read(&exe), "old", "{name}");
        }
        assert_eq!(replace_with_installer(&exe, || write("new")(&exe)), Ok(()));
        assert_eq!(read(&exe), "new");
    }

    #[test]
    fn leftovers_keep_the_old_program_when_it_is_the_only_one() {
        let dir = Dir::new("leftovers");
        let exe = dir.0.join("otr.exe");
        let old = dir.file("otr.exe.update-old", "old");
        remove_leftovers(&exe, &dir.0.join("updates"));
        assert!(old.is_file());
        dir.file("otr.exe", "new");
        remove_leftovers(&exe, &dir.0.join("updates"));
        assert!(!old.is_file());
    }
}
