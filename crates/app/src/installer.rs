use crate::{option, platform, skills};
use anyhow::{bail, Context, Result};
use scb_core::{
    config::{self, Change},
    w, Installation,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use windows::{
    core::PCWSTR,
    Win32::{
        System::{
            Com::CLSIDFromProgID,
            Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE},
        },
        UI::WindowsAndMessaging::*,
    },
};
const SCRIPT_KEY: &str = "S:\"Script Filename V2\"";
const USE_KEY: &str = "D:\"Use Script File\"";
const UNINSTALL_KEY: &str =
    "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\SecureCRTBridge";
const SKILL: &str = include_str!("../../../assets/skill/SKILL.md");
#[derive(Clone, Serialize, Deserialize)]
pub struct Candidate {
    pub launcher: PathBuf,
    pub executable: PathBuf,
    pub config: PathBuf,
}
#[derive(Serialize, Deserialize, Default)]
struct Journal {
    changes: Vec<Change>,
    registry: Vec<RegChange>,
    files: BTreeMap<PathBuf, String>,
    skipped: Vec<String>,
    #[serde(default)]
    skill_dirs: Vec<PathBuf>,
}
#[derive(Serialize, Deserialize)]
struct RegChange {
    key: String,
    name: String,
    before: Option<String>,
    after: String,
}
fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
pub fn candidate(path: &Path) -> Option<Candidate> {
    let p = if path.is_dir() {
        if path.join("SecureCRTPortable.exe").exists() {
            path.join("SecureCRTPortable.exe")
        } else {
            path.join("SecureCRT.exe")
        }
    } else {
        path.into()
    };
    let name = p.file_name()?.to_string_lossy();
    let parent = p.parent()?;
    if name.eq_ignore_ascii_case("SecureCRTPortable.exe")
        && parent.join("App/Clients/SecureCRT.exe").exists()
    {
        return Some(Candidate {
            launcher: p.clone(),
            executable: parent.join("App/Clients/SecureCRT.exe"),
            config: parent.join("Data/Config"),
        });
    }
    if !name.eq_ignore_ascii_case("SecureCRT.exe") || !p.exists() {
        return None;
    }
    if let Some(root) = parent.parent().and_then(Path::parent) {
        if root.join("SecureCRTPortable.exe").exists() {
            return candidate(&root.join("SecureCRTPortable.exe"));
        }
    }
    let config = platform::reg_get(
        HKEY_CURRENT_USER,
        "Software\\VanDyke\\SecureCRT",
        "Config Path",
    )
    .map(PathBuf::from)
    .unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("VanDyke/Config")
    });
    Some(Candidate {
        launcher: p.clone(),
        executable: p,
        config,
    })
}
pub fn detect() -> Vec<Candidate> {
    let mut paths = Vec::new();
    if let Ok(i) = Installation::load() {
        paths.push(i.launcher);
    }
    for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        for key in [
            "Software\\Microsoft\\Windows\\CurrentVersion\\App Paths\\SecureCRT.exe",
            "Software\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\App Paths\\SecureCRT.exe",
        ] {
            if let Some(p) = platform::reg_get(root, key, "") {
                paths.push(PathBuf::from(p.trim_matches('"')));
            }
        }
    }
    for env in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(p) = std::env::var_os(env) {
            paths.push(PathBuf::from(&p).join("VanDyke Software/SecureCRT/SecureCRT.exe"));
            paths.push(PathBuf::from(p).join("VanDyke Software/Clients/SecureCRT.exe"));
        }
    }
    let roots = [
        PathBuf::from("D:/Tools"),
        PathBuf::from("C:/Tools"),
        PathBuf::from("C:/Program Files"),
        PathBuf::from("C:/Program Files (x86)"),
    ];
    let until = Instant::now() + Duration::from_secs(4);
    let mut stack: Vec<_> = roots.into_iter().map(|p| (p, 0)).collect();
    let mut seen = 0;
    while let Some((dir, depth)) = stack.pop() {
        if seen > 30000 || Instant::now() > until {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            seen += 1;
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_lowercase();
            if name == "securecrt.exe" || name == "securecrtportable.exe" {
                paths.push(p.clone());
            }
            if depth < 5
                && e.file_type().is_ok_and(|f| f.is_dir() && !f.is_symlink())
                && !matches!(
                    name.as_str(),
                    "node_modules" | ".git" | "target" | "windows" | ".build"
                )
            {
                stack.push((p, depth + 1));
            }
        }
    }
    let mut result = BTreeMap::new();
    for p in paths {
        if let Some(c) = candidate(&p) {
            result.insert(c.executable.to_string_lossy().to_lowercase(), c);
        }
    }
    result.into_values().collect()
}
fn resolve(args: &[String], repair: bool) -> Result<Candidate> {
    let noninteractive = args.iter().any(|s| s == "--noninteractive");
    let mut found = if let Some(p) = option(args, "--path") {
        candidate(Path::new(p)).context("Selected path is not a SecureCRT installation")?
    } else if repair {
        let i = Installation::load()?;
        Candidate {
            launcher: i.launcher,
            executable: i.securecrt_exe,
            config: i.config_dir,
        }
    } else {
        if noninteractive {
            bail!("请选择 SecureCRT 安装目录。");
        }
        let candidates = detect();
        let mut picked = None;
        for c in candidates {
            let text = format!(
                "安装到此 SecureCRT？\n\n{}\n\n配置目录：{}\n\n选择“否”继续查找；“取消”退出。",
                c.launcher.display(),
                c.config.display()
            );
            match unsafe {
                MessageBoxW(
                    None,
                    PCWSTR(w(text).as_ptr()),
                    PCWSTR(w("SecureCRT Bridge 安装").as_ptr()),
                    MB_YESNOCANCEL | MB_ICONQUESTION,
                )
            } {
                IDYES => {
                    picked = Some(c);
                    break;
                }
                IDCANCEL => bail!("Installation cancelled"),
                _ => {}
            }
        }
        if let Some(c) = picked {
            c
        } else {
            candidate(&platform::choose_file(
                "选择 SecureCRT.exe 或 SecureCRTPortable.exe",
                "SecureCRT.exe",
            )?)
            .context("Invalid SecureCRT path")?
        }
    };
    if let Some(p) = option(args, "--config") {
        found.config = p.into();
    }
    if !found.config.join("Sessions/Default.ini").exists() {
        if noninteractive {
            bail!("配置目录中找不到 Sessions\\Default.ini，请选择正确的配置目录。");
        }
        let ini = platform::choose_file("选择配置目录中的 Sessions\\Default.ini", "Default.ini")?;
        if ini
            .file_name()
            .is_none_or(|n| !n.eq_ignore_ascii_case("Default.ini"))
        {
            bail!("Select Sessions/Default.ini");
        }
        found.config = ini
            .parent()
            .and_then(Path::parent)
            .context("Invalid config path")?
            .into();
    }
    platform::validate_exe(&found.executable)?;
    Ok(found)
}
fn journal_path() -> PathBuf {
    scb_core::data_dir().join("install-journal.json")
}
fn save(j: &Journal) -> Result<()> {
    scb_core::save_json(&journal_path(), j)
}
fn write_owned(j: &mut Journal, path: &Path, bytes: &[u8]) -> Result<()> {
    write_owned_with(j, &[(path, bytes)], &save)
}
fn write_owned_with(
    j: &mut Journal,
    files: &[(&Path, &[u8])],
    persist: &dyn Fn(&Journal) -> Result<()>,
) -> Result<()> {
    let mut updates = Vec::with_capacity(files.len());
    for &(path, bytes) in files {
        let update = match std::fs::read(path) {
            Ok(old) if old == bytes => false,
            Ok(old) => {
                if j.files.get(path) != Some(&hash(&old)) {
                    bail!(
                        "Refusing to overwrite a file modified outside Bridge: {}",
                        path.display()
                    );
                }
                // Probe without modifying content. Windows also requires this
                // handle to close before atomic replacement can proceed.
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(path)
                    .with_context(|| {
                        format!(
                            "无法更新文件：{}。请关闭使用该文件的程序，并确认当前用户有写入权限",
                            path.display()
                        )
                    })?;
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("读取待安装文件失败：{}", path.display()));
            }
        };
        updates.push(update);
    }
    for (&(path, bytes), changed) in files.iter().zip(updates) {
        if changed {
            scb_core::atomic_write(path, bytes)?;
        }
        j.files.insert(path.into(), hash(bytes));
        persist(j)?;
    }
    Ok(())
}
fn skill_preflight(j: &Journal, paths: &mut [PathBuf]) -> Result<()> {
    for dir in paths {
        // Reuse the journal spelling on Windows before comparing owned hashes.
        if let Some(path) = j
            .files
            .keys()
            .find(|p| skills::path_eq(p, &dir.join("SKILL.md")))
        {
            *dir = path
                .parent()
                .context("Invalid skill journal path")?
                .to_path_buf();
        }
        let path = dir.join("SKILL.md");
        if path.exists() {
            let bytes = std::fs::read(&path)?;
            if bytes != SKILL.as_bytes() && j.files.get(&path) != Some(&hash(&bytes)) {
                bail!(
                    "Skill 文件已有用户内容，请取消该客户端或选择其他目录：{}",
                    path.display()
                );
            }
        }
    }
    Ok(())
}
fn sync_skills(
    j: &mut Journal,
    previous: &[PathBuf],
    selected: &[PathBuf],
    persist: &dyn Fn(&Journal) -> Result<()>,
    progress: &dyn Fn(u32, &str),
) -> Result<()> {
    for dir in previous.iter().chain(selected) {
        if !j.skill_dirs.iter().any(|p| skills::path_eq(p, dir)) {
            j.skill_dirs.push(dir.clone());
        }
    }
    persist(j)?;
    for dir in selected {
        write_owned_with(j, &[(&dir.join("SKILL.md"), SKILL.as_bytes())], persist)?;
        progress(
            49,
            &format!("AI Skill 已安装：{}", dir.join("SKILL.md").display()),
        );
    }
    for dir in j.skill_dirs.clone() {
        if selected.iter().any(|p| skills::path_eq(p, &dir)) {
            continue;
        }
        let path = dir.join("SKILL.md");
        if let Some(expected) = j.files.get(&path) {
            match std::fs::read(&path) {
                Ok(bytes) if hash(&bytes) == *expected => {
                    std::fs::remove_file(&path)?;
                    j.files.remove(&path);
                    persist(j)?;
                    let _ = std::fs::remove_dir(&dir);
                    progress(50, &format!("已移除取消勾选的 Skill：{}", path.display()));
                }
                Ok(_) => {
                    let message = format!("用户修改的 Skill 已保留：{}", path.display());
                    progress(50, &message);
                    j.skipped.push(message);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    j.files.remove(&path);
                    persist(j)?;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
    if selected.is_empty() {
        progress(52, "已跳过 AI Skill 安装，桥接接口仍可正常使用");
    } else {
        progress(
            52,
            &format!("AI Skill 安装完成，共 {} 个目录", selected.len()),
        );
    }
    Ok(())
}
fn registration_matches(current: Option<&str>, old: &RegChange) -> bool {
    // A removed application-owned value is repairable. Read failures are errors,
    // never absence; a different existing value still requires explicit resolution.
    is_display_version(&old.key, &old.name)
        || current.is_none()
        || current == Some(&old.after)
        || current == old.before.as_deref()
}
fn is_display_version(key: &str, name: &str) -> bool {
    key.eq_ignore_ascii_case(UNINSTALL_KEY) && name.eq_ignore_ascii_case("DisplayVersion")
}
fn registry_preflight(j: &Journal) -> Result<()> {
    for old in &j.registry {
        // Display metadata is overwritten by the chosen installer, in either
        // version direction. Do not make it an ownership or upgrade gate.
        if is_display_version(&old.key, &old.name) {
            continue;
        }
        let current = platform::reg_get_checked(HKEY_CURRENT_USER, &old.key, &old.name)?;
        if !registration_matches(current.as_deref(), old) {
            bail!("桥接注册项已有其他内容，请先核对：{} {}\n实际值：{:?}\n上次安装值：{:?}\n原始值：{:?}", old.key, old.name, current, old.after, old.before);
        }
    }
    Ok(())
}
fn set_reg(j: &mut Journal, key: &str, name: &str, value: &str) -> Result<()> {
    if let Some(index) = j
        .registry
        .iter()
        .position(|r| r.key == key && r.name == name)
    {
        if !is_display_version(key, name) {
            let current = platform::reg_get_checked(HKEY_CURRENT_USER, key, name)?;
            if !registration_matches(current.as_deref(), &j.registry[index]) {
                bail!("Registry value changed outside Bridge: {key} {name}");
            }
        }
        j.registry[index].after = value.into();
    } else {
        j.registry.push(RegChange {
            key: key.into(),
            name: name.into(),
            before: platform::reg_get_checked(HKEY_CURRENT_USER, key, name)?,
            after: value.into(),
        });
    }
    save(j)?;
    platform::reg_set(key, name, Some(value))
}
fn session_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut stack = vec![root.into()];
    let mut files = Vec::new();
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(dir)?.flatten() {
            let p = e.path();
            let ft = e.file_type()?;
            if ft.is_dir() && !ft.is_symlink() {
                stack.push(p);
            } else if p.extension().is_some_and(|s| s.eq_ignore_ascii_case("ini"))
                && !p
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("__"))
            {
                files.push(p);
            }
        }
    }
    Ok(files)
}
fn hook(j: &mut Journal, file: &Path, install: &Installation) -> Result<()> {
    let (text, _) = config::decode(&std::fs::read(file)?)?;
    let current = config::values(&text);
    let protocol = current
        .get("S:\"Protocol Name\"")
        .map(String::as_str)
        .unwrap_or("SSH2");
    if !matches!(protocol, "SSH2" | "SSH1" | "Telnet") {
        return Ok(());
    }
    if let Some(previous) = j.changes.iter().find(|c| c.path == file) {
        if config::reapply(previous)? {
            return Ok(());
        }
        j.skipped.push(format!(
            "{}: Bridge hook was edited by user; left unchanged",
            file.display()
        ));
        return Ok(());
    }
    let old_script = current.get(SCRIPT_KEY).cloned().unwrap_or_default();
    let enabled = current
        .get(USE_KEY)
        .is_some_and(|s| s != "00000000" && s != "0");
    let previous = if enabled && !old_script.is_empty() {
        let bytes = std::fs::read(&old_script)
            .with_context(|| format!("Read existing script: {old_script}"))?;
        let (script, _) = config::decode(&bytes)?;
        let lang = script
            .lines()
            .find(|l| l.trim_start().starts_with("#$language"))
            .and_then(|l| l.split('"').nth(1))
            .unwrap_or("");
        if lang == scb_core::ENGINE_PROGID
            || lang.is_empty()
            || unsafe { CLSIDFromProgID(PCWSTR(w(lang).as_ptr())) }.is_err()
        {
            j.skipped.push(format!(
                "{}: Existing script language cannot be chained via ActiveX; kept unchanged",
                file.display()
            ));
            return Ok(());
        }
        old_script
    } else {
        String::new()
    };
    let descriptor = install.install_dir.join("hooks").join(format!(
        "{}.scb",
        &hash(file.to_string_lossy().as_bytes())[..24]
    ));
    let entry = format!(
        "#$language = \"{}\"\r\n#$interface = \"1.0\"\r\n{}\r\n",
        scb_core::ENGINE_PROGID,
        json!({"previous_script":previous})
    );
    write_owned(j, &descriptor, entry.as_bytes())?;
    let updates: BTreeMap<String, String> = BTreeMap::from([
        (USE_KEY.into(), "00000001".into()),
        (SCRIPT_KEY.into(), descriptor.to_string_lossy().to_string()),
    ]);
    let original = updates
        .keys()
        .map(|key| (key.clone(), current.get(key).cloned()))
        .collect();
    // Journal before mutation makes interrupted installs recoverable.
    let change = Change {
        path: file.into(),
        original,
        installed: updates.clone(),
    };
    j.changes.push(change);
    save(j)?;
    config::install_patch(file, updates, &scb_core::data_dir().join("backups"))?;
    Ok(())
}
pub fn install(args: &[String], repair: bool) -> Result<Value> {
    install_with_progress(args, repair, &|_, _| {})
}
pub fn validate(args: &[String]) -> Result<()> {
    let c = resolve(args, false)?;
    if !platform::securecrt_processes()?.is_empty() {
        bail!("请先关闭 SecureCRT，再继续安装。安装器不会关闭现有 SSH 会话。");
    }
    let old = Installation::load_optional()?;
    let dir = option(args, "--install-dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::setup::default_directory(old.as_ref()));
    crate::setup::validate_directory(&dir)?;
    crate::setup::validate_uninstaller(args)?;
    if let Some(old) = old.as_ref() {
        if !skills::path_eq(&old.install_dir, &dir)
            || !skills::path_eq(&old.config_dir, &c.config)
            || !skills::path_eq(&old.securecrt_exe, &c.executable)
        {
            bail!("升级须沿用原安装目录和 SecureCRT 配置；更换位置请先卸载旧版。");
        }
    }
    let mut paths = skills::selected(args, old.as_ref())?;
    let journal = scb_core::load_optional_json(&journal_path())?.unwrap_or_default();
    registry_preflight(&journal)?;
    skill_preflight(&journal, &mut paths)
}
pub fn install_with_progress(
    args: &[String],
    repair: bool,
    progress: &dyn Fn(u32, &str),
) -> Result<Value> {
    progress(0, "检查安装包、路径和 SecureCRT 状态");
    if crate::ENGINE.is_empty() || crate::SESSION.is_empty() {
        bail!("Development binary has no bundled engine; run build.ps1 release");
    }
    let mut c = resolve(args, repair)?;
    if !platform::securecrt_processes()?.is_empty() {
        bail!("请先关闭 SecureCRT（避免它退出时覆盖登录配置），再运行安装器。现有 SSH 会话没有被关闭或修改。");
    }
    let previous_install = Installation::load_optional()?;
    let mut dir = option(args, "--install-dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::setup::default_directory(previous_install.as_ref()));
    crate::setup::validate_directory(&dir)?;
    crate::setup::validate_uninstaller(args)?;
    let mut skill_dirs = skills::selected(args, previous_install.as_ref())?;
    let mut j: Journal = scb_core::load_optional_json(&journal_path())?.unwrap_or_default();
    skill_preflight(&j, &mut skill_dirs)?;
    registry_preflight(&j)?;
    if let Some(old) = previous_install.as_ref() {
        if !skills::path_eq(&old.install_dir, &dir)
            || !skills::path_eq(&old.config_dir, &c.config)
            || !skills::path_eq(&old.securecrt_exe, &c.executable)
        {
            bail!("A different SecureCRT installation or configuration is registered. Uninstall it before changing installation location.");
        }
        // Windows discovery may return different casing. Keep recorded spellings
        // so owned-file hashes and original configuration journal stay continuous.
        dir = old.install_dir.clone();
        c.launcher = old.launcher.clone();
        c.executable = old.securecrt_exe.clone();
        c.config = old.config_dir.clone();
    }
    platform::private_directory(&scb_core::data_dir())?;
    progress(10, "安装参数检查通过，准备停止旧服务");
    platform::stop_server()?;
    progress(20, "旧服务已停止，读取安装记录并保留原配置备份");
    j.skipped.clear();
    std::fs::create_dir_all(&dir)?;
    let install = Installation {
        version: scb_core::VERSION.into(),
        install_dir: dir.clone(),
        securecrt_exe: c.executable,
        launcher: c.launcher,
        config_dir: c.config,
        skill_dir: skill_dirs.first().cloned().unwrap_or_default(),
        skill_dirs: Some(skill_dirs.clone()),
    };
    // A first install needs discovery for recovery. An upgrade keeps the old
    // version recorded until its files and configuration have been written.
    if previous_install.is_none() {
        scb_core::save_json(&scb_core::data_dir().join("installation.json"), &install)?;
    }
    let exe = std::env::current_exe()?;
    let bytes =
        std::fs::read(&exe).with_context(|| format!("读取安装程序载荷失败：{}", exe.display()))?;
    let uninstaller = option(args, "--external-uninstaller")
        .map(|path| std::fs::read(path).with_context(|| format!("读取卸载程序失败：{path}")))
        .transpose()?;
    let program_paths = [
        dir.join("scb_engine.dll"),
        dir.join("securecrt-bridge.exe"),
        dir.join("securecrt-session.exe"),
        dir.join("Uninstall.exe"),
    ];
    let mut programs = vec![
        (program_paths[0].as_path(), crate::ENGINE),
        (program_paths[1].as_path(), bytes.as_slice()),
        (program_paths[2].as_path(), crate::SESSION),
    ];
    if let Some(bytes) = &uninstaller {
        programs.push((program_paths[3].as_path(), bytes.as_slice()));
    }
    progress(28, "检查程序文件是否可更新；如被占用，请关闭对应接入进程");
    write_owned_with(&mut j, &programs, &save)?;
    progress(43, "终端接入模块、本地服务和命令行程序已写入");
    let previous_skills = previous_install
        .as_ref()
        .map(Installation::skill_paths)
        .unwrap_or_default();
    sync_skills(&mut j, &previous_skills, &skill_dirs, &save, progress)?;
    write_owned(
        &mut j,
        &dir.join("README.txt"),
        include_bytes!("../../../assets/README.txt"),
    )?;
    write_owned(
        &mut j,
        &dir.join("LICENSE.txt"),
        include_bytes!("../../../LICENSE"),
    )?;
    write_owned(
        &mut j,
        &dir.join("THIRD_PARTY_LICENSES.txt"),
        include_bytes!("../../../assets/THIRD_PARTY_LICENSES.txt"),
    )?;
    progress(
        54,
        &format!("程序安装目录：{}", install.install_dir.display()),
    );
    progress(
        56,
        &format!("SecureCRT 配置目录：{}", install.config_dir.display()),
    );
    let cls = format!("Software\\Classes\\CLSID\\{}", scb_core::ENGINE_CLSID);
    set_reg(&mut j, &cls, "", "SecureCRT Bridge Native Scripting Engine")?;
    set_reg(
        &mut j,
        &format!("{cls}\\InprocServer32"),
        "",
        &dir.join("scb_engine.dll").to_string_lossy(),
    )?;
    set_reg(
        &mut j,
        &format!("{cls}\\InprocServer32"),
        "ThreadingModel",
        "Apartment",
    )?;
    set_reg(
        &mut j,
        &format!("{cls}\\ProgID"),
        "",
        scb_core::ENGINE_PROGID,
    )?;
    for cat in [
        "{F0B7A1A1-9847-11CF-8F20-00805F2CD064}",
        "{F0B7A1A2-9847-11CF-8F20-00805F2CD064}",
    ] {
        set_reg(
            &mut j,
            &format!("{cls}\\Implemented Categories\\{cat}"),
            "",
            "",
        )?;
    }
    let prog = format!("Software\\Classes\\{}", scb_core::ENGINE_PROGID);
    set_reg(&mut j, &prog, "", "SecureCRT Bridge Native")?;
    set_reg(
        &mut j,
        &format!("{prog}\\CLSID"),
        "",
        scb_core::ENGINE_CLSID,
    )?;
    set_reg(&mut j, &format!("{prog}\\OLEScript"), "", "")?;
    progress(62, "终端接入组件已注册，正在配置自动接入");
    let files = session_files(&install.config_dir.join("Sessions"))?;
    let count = files.len().max(1);
    for (i, file) in files.iter().enumerate() {
        hook(&mut j, file, &install)?;
        progress(
            62 + (i + 1) as u32 * 20 / count as u32,
            &format!(
                "已处理会话配置 {}/{}：{}",
                i + 1,
                files.len(),
                file.file_name().unwrap_or_default().to_string_lossy()
            ),
        );
    }
    let exe = dir.join("securecrt-bridge.exe");
    let startup = format!("\"{}\" serve", exe.display());
    set_reg(
        &mut j,
        "Software\\Microsoft\\Windows\\CurrentVersion\\Run",
        "SecureCRTBridge",
        &startup,
    )?;
    let uninst = UNINSTALL_KEY;
    for (name, value) in [
        ("DisplayName", "SecureCRT Bridge".to_owned()),
        ("DisplayVersion", scb_core::VERSION.into()),
        ("InstallLocation", dir.to_string_lossy().to_string()),
        (
            "UninstallString",
            if dir.join("Uninstall.exe").exists() {
                format!("\"{}\"", dir.join("Uninstall.exe").display())
            } else {
                format!("\"{}\" uninstall --gui", exe.display())
            },
        ),
    ] {
        set_reg(&mut j, uninst, name, &value)?;
    }
    progress(90, "自动启动和卸载信息已设置");
    progress(
        92,
        &format!(
            "原配置备份目录：{}",
            scb_core::data_dir().join("backups").display()
        ),
    );
    save(&j)?;
    scb_core::save_json(&scb_core::data_dir().join("installation.json"), &install)?;
    progress(95, "正在启动并检查本地服务");
    crate::start()?;
    for skipped in &j.skipped {
        progress(98, &format!("保留原配置：{skipped}"));
    }
    progress(100, "安装完成，可以打开 SecureCRT");
    if args.is_empty() || args.iter().any(|s| s == "--gui") {
        platform::message(&format!("安装完成。\n\n重新连接 SecureCRT 后即可自动接入。\n托盘菜单可暂停、恢复或退出。\n\n配置已备份，Skill 安装目录数：{}。\n保留项：{}",skill_dirs.len(),j.skipped.len()),false);
    }
    Ok(
        json!({"ok":true,"installation":install,"hooked_sessions":j.changes.len(),"skipped":j.skipped}),
    )
}
pub fn uninstall(args: &[String]) -> Result<Value> {
    uninstall_with_progress(args, &|_, _| {})
}
pub fn uninstall_with_progress(args: &[String], progress: &dyn Fn(u32, &str)) -> Result<Value> {
    progress(0, "检查已安装版本和 SecureCRT 状态");
    let install = Installation::load()?;
    if let Some(expected) = option(args, "--expect-dir") {
        if !skills::path_eq(&install.install_dir, Path::new(expected)) {
            bail!("当前安装位置与此卸载程序不匹配，未进行卸载。");
        }
    }
    if !platform::securecrt_processes()?.is_empty() {
        bail!("请先关闭 SecureCRT，再卸载桥接模块。");
    }
    let mut conflicts = Vec::new();
    let j: Journal = scb_core::load_json(&journal_path())?;
    progress(10, "正在停止本地服务");
    platform::stop_server()?;
    progress(25, "正在恢复原来的会话登录配置");
    for change in &j.changes {
        if change.path.try_exists()? {
            for key in config::restore(change)? {
                conflicts.push(format!("{}: {key}", change.path.display()));
            }
        }
    }
    progress(45, "正在移除接入注册、启动项和卸载信息");
    for r in j.registry.iter().rev() {
        let current = platform::reg_get_checked(HKEY_CURRENT_USER, &r.key, &r.name)?;
        if current.as_deref() == Some(&r.after) {
            platform::reg_set(&r.key, &r.name, r.before.as_deref())?;
        } else if current != r.before {
            conflicts.push(format!("Registry: {} {}", r.key, r.name));
        }
    }
    progress(65, "正在移除程序和 AI skill，保留用户修改的文件");
    // Never recursively delete an installation tree or remove user-edited files.
    for (path, expected) in &j.files {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if hash(&bytes) == *expected {
            if let Err(error) = std::fs::remove_file(path) {
                conflicts.push(format!("File retained: {} ({error})", path.display()));
            }
        } else {
            conflicts.push(format!("User-modified file retained: {}", path.display()));
        }
    }
    let _ = std::fs::remove_dir(install.install_dir.join("hooks"));
    let _ = std::fs::remove_dir(&install.install_dir);
    for dir in install.skill_paths().iter().chain(&j.skill_dirs) {
        let _ = std::fs::remove_dir(dir);
    }
    for name in ["connection.json", "installation.json"] {
        match std::fs::remove_file(scb_core::data_dir().join(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    // Retain the journal/backups for recovery; a subsequent install starts a new journal.
    let archived = scb_core::data_dir().join(format!("uninstalled-{}.json", scb_core::now_ms()));
    std::fs::rename(journal_path(), archived)?;
    for conflict in &conflicts {
        progress(95, &format!("保留项：{conflict}"));
    }
    progress(100, "卸载完成，原配置备份已保留");
    if args.iter().any(|s| s == "--gui") {
        platform::message(
            &format!(
                "自动接入、启动项和 skill 已卸载。\n原配置备份保留在：{}\n\n保留项：{}",
                scb_core::data_dir().display(),
                conflicts.join("\n")
            ),
            false,
        );
    }
    Ok(json!({"ok":true,"retained":conflicts,"backups":scb_core::data_dir().join("backups")}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn occupied_payload_blocks_the_whole_batch_without_changing_the_journal() {
        use std::{cell::Cell, os::windows::fs::OpenOptionsExt};
        use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let root = std::env::temp_dir().join(format!("scb-payload-{}", scb_core::id()));
        std::fs::create_dir(&root).unwrap();
        let first = root.join("engine.dll");
        let second = root.join("bridge.exe");
        let mut journal = Journal::default();
        for path in [&first, &second] {
            std::fs::write(path, b"old").unwrap();
            journal.files.insert(path.clone(), hash(b"old"));
        }
        let saves = Cell::new(0);
        let persist = |_: &Journal| {
            saves.set(saves.get() + 1);
            Ok(())
        };
        let before = serde_json::to_value(&journal).unwrap();
        let blocker = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ.0)
            .open(&second)
            .unwrap();
        let files = [
            (first.as_path(), b"new".as_slice()),
            (second.as_path(), b"new"),
        ];
        let error = write_owned_with(&mut journal, &files, &persist).unwrap_err();
        assert!(format!("{error:#}").contains(&second.display().to_string()));
        assert_eq!(std::fs::read(&first).unwrap(), b"old");
        assert_eq!(std::fs::read(&second).unwrap(), b"old");
        assert_eq!(serde_json::to_value(&journal).unwrap(), before);
        assert_eq!(saves.get(), 0);
        // The failed batch must release its earlier write handles.
        drop(
            std::fs::OpenOptions::new()
                .write(true)
                .share_mode(0)
                .open(&first)
                .unwrap(),
        );
        drop(blocker);
        write_owned_with(&mut journal, &files, &persist).unwrap();
        assert_eq!(saves.get(), 2);
        for path in [&first, &second] {
            assert_eq!(std::fs::read(path).unwrap(), b"new");
            assert_eq!(journal.files.get(path), Some(&hash(b"new")));
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(root).unwrap();
    }
    #[test]
    fn missing_owned_registration_can_be_repaired_but_foreign_values_cannot() {
        let old = RegChange {
            key: "fixture".into(),
            name: "".into(),
            before: Some("original".into()),
            after: "bridge".into(),
        };
        assert!(registration_matches(None, &old));
        assert!(registration_matches(Some("bridge"), &old));
        assert!(registration_matches(Some("original"), &old));
        assert!(!registration_matches(Some("user change"), &old));
    }
    #[test]
    fn display_version_does_not_block_upgrade_or_downgrade() {
        let mut old = RegChange {
            key: UNINSTALL_KEY.into(),
            name: "DisplayVersion".into(),
            before: Some("0.1.3".into()),
            after: "0.1.10".into(),
        };
        for current in [None, Some("0.1.7"), Some("0.1.99"), Some("custom build")] {
            assert!(registration_matches(current, &old));
        }
        old.name = "InstallLocation".into();
        assert!(!registration_matches(Some("foreign path"), &old));
        old.key = "Software\\OtherApp".into();
        old.name = "DisplayVersion".into();
        assert!(!registration_matches(Some("0.1.7"), &old));
    }
    #[test]
    fn multi_skill_install_upgrade_skip_and_preserve_edits() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("scb-skill-install-{}", scb_core::id()));
        let codex = root.join("codex/skills/securecrt-bridge");
        let dsh = root.join("dsh/skills/securecrt-bridge");
        let custom = root.join("custom/securecrt-bridge");
        let mut j = Journal::default();
        let persist = |_: &Journal| Ok(());
        let progress = |_: u32, _: &str| {};
        sync_skills(
            &mut j,
            &[],
            &[codex.clone(), dsh.clone()],
            &persist,
            &progress,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(codex.join("SKILL.md")).unwrap(),
            SKILL.as_bytes()
        );
        assert_eq!(
            std::fs::read(dsh.join("SKILL.md")).unwrap(),
            SKILL.as_bytes()
        );
        // Old single-directory journals migrate and a changed file is never overwritten.
        j.skill_dirs.clear();
        std::fs::write(dsh.join("SKILL.md"), b"user edit").unwrap();
        let mut conflicting = vec![dsh.clone()];
        assert!(skill_preflight(&j, &mut conflicting).is_err());
        sync_skills(
            &mut j,
            &[codex.clone(), dsh.clone()],
            std::slice::from_ref(&custom),
            &persist,
            &progress,
        )
        .unwrap();
        assert!(!codex.exists());
        assert_eq!(std::fs::read(dsh.join("SKILL.md")).unwrap(), b"user edit");
        assert_eq!(j.skipped.len(), 1);
        assert!(custom.join("SKILL.md").exists());
        sync_skills(
            &mut j,
            std::slice::from_ref(&custom),
            &[],
            &persist,
            &progress,
        )
        .unwrap();
        assert!(!custom.exists());
        assert!(dsh.join("SKILL.md").exists());
        // Delete only this fixture's known leaf files and empty directories.
        std::fs::remove_file(dsh.join("SKILL.md")).unwrap();
        for dir in [
            dsh,
            root.join("dsh/skills"),
            root.join("dsh"),
            root.join("codex/skills"),
            root.join("codex"),
            root.join("custom"),
            root,
        ] {
            std::fs::remove_dir(dir).unwrap();
        }
    }
    #[test]
    fn detects_portable_layout() {
        let root = std::env::temp_dir().join(format!("scb-layout-{}", scb_core::id()));
        std::fs::create_dir_all(root.join("App/Clients")).unwrap();
        std::fs::write(root.join("SecureCRTPortable.exe"), []).unwrap();
        std::fs::write(root.join("App/Clients/SecureCRT.exe"), []).unwrap();
        let c = candidate(&root).unwrap();
        assert!(c.executable.ends_with("App/Clients/SecureCRT.exe"));
        assert!(c.config.ends_with("Data/Config"));
        assert!(skills::path_eq(
            &candidate(&c.executable).unwrap().launcher,
            &c.launcher
        ));
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn upgrade_path_matching_ignores_windows_case_and_separators() {
        assert!(skills::path_eq(
            Path::new("d:\\example\\SecureCRT\\Data/Config"),
            Path::new("D:/Example/SecureCRT/Data/Config")
        ));
        assert!(!skills::path_eq(
            Path::new("D:/SecureCRT"),
            Path::new("D:/SecureCRT2")
        ));
    }
}
