#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! evclean 清理审批台
//!
//! 两个页签：
//! - 「一键清理」：把可清理内容按人话分类（用户临时文件、浏览器缓存、开发工具缓存…）列出来，
//!   勾选后提交审批，审批弹窗只显示分类和大小，不甩原始路径。
//! - 「Everything 搜索」：直接用 es.exe 查 Everything 的 NTFS 索引，适合进阶排查。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

use eframe::egui;

const FOF_ALLOWUNDO: u16 = 0x0040;
const FOF_NOCONFIRMATION: u16 = 0x0010;
const FOF_SILENT: u16 = 0x0004;
const FOF_NOERRORUI: u16 = 0x0400;
const FOF_NOCONFIRMMKDIR: u16 = 0x0200;
const FO_DELETE: u32 = 3;
/// 控制台子进程不弹黑窗口：GUI 进程每次调 es.exe 否则都会闪一个控制台窗口
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 840.0])
            .with_min_inner_size([1000.0, 620.0]),
        ..Default::default()
    };
    eframe::run_native(
        "evclean 清理审批台",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}

// ---------- 字体 ----------

fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let candidates = [
        r"C:\Windows\Fonts\Deng.ttf",
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\simsun.ttc",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let name = "cjk".to_string();
            fonts.font_data.insert(
                name.clone(),
                std::sync::Arc::new(egui::FontData::from_owned(bytes)),
            );
            if let Some(fam) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                fam.insert(0, name.clone());
            }
            if let Some(fam) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
                fam.push(name);
            }
            break;
        }
    }
    ctx.set_fonts(fonts);
}

fn setup_style(ctx: &egui::Context) {
    use egui::{FontFamily, FontId, TextStyle};
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(10.0, 8.0);
        style.spacing.button_padding = egui::vec2(16.0, 8.0);
        style.spacing.interact_size.y = 32.0;
        style.text_styles.insert(
            TextStyle::Heading,
            FontId::new(26.0, FontFamily::Proportional),
        );
        style
            .text_styles
            .insert(TextStyle::Body, FontId::new(15.5, FontFamily::Proportional));
        style.text_styles.insert(
            TextStyle::Button,
            FontId::new(15.5, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Small,
            FontId::new(13.0, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Monospace,
            FontId::new(14.5, FontFamily::Monospace),
        );
    });
}

// ---------- 格式化 ----------

fn human_size(n: u64) -> String {
    let f = n as f64;
    if f >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.2} GB", f / (1024.0 * 1024.0 * 1024.0))
    } else if f >= 1024.0 * 1024.0 {
        format!("{:.1} MB", f / (1024.0 * 1024.0))
    } else if f >= 1024.0 {
        format!("{:.0} KB", f / 1024.0)
    } else {
        format!("{} B", n)
    }
}

fn ft_to_date(ft: i64) -> String {
    if ft <= 0 {
        return "?".to_string();
    }
    let secs = ft / 10_000_000 - 11_644_473_600;
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|d| {
            d.with_timezone(&chrono::Local)
                .format("%Y-%m-%d")
                .to_string()
        })
        .unwrap_or_else(|| "?".to_string())
}

// ---------- Everything (es.exe) ----------

#[derive(Clone, Debug, serde::Deserialize)]
struct EsItem {
    filename: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    date_modified: Option<i64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortMode {
    SizeDesc,
    DateDesc,
    NameAsc,
}

impl SortMode {
    fn label(self) -> &'static str {
        match self {
            SortMode::SizeDesc => "大小从大到小",
            SortMode::DateDesc => "修改时间从新到旧",
            SortMode::NameAsc => "名称",
        }
    }

    fn args(self) -> &'static [&'static str] {
        match self {
            SortMode::SizeDesc => &["-sort", "size", "-sort-descending"],
            SortMode::DateDesc => &["-sort", "date-modified", "-sort-descending"],
            SortMode::NameAsc => &["-sort", "name"],
        }
    }
}

fn split_query(query: &str) -> Vec<String> {
    query.split_whitespace().map(|s| s.to_string()).collect()
}

fn decode_es_output(stdout: &[u8]) -> Result<String, String> {
    let (text, _, _) = encoding_rs::GBK.decode(stdout);
    let text = text.trim().to_string();
    if text.contains("Error 8") || text.contains("IPC not found") {
        return Err("Everything 没在运行（或它是管理员权限运行的，普通权限连不上）。请稍后重试，会自动尝试拉起普通权限的便携版".to_string());
    }
    Ok(text)
}

/// es.exe 会把目录也列出来（路径以 \ 结尾、size 为 null）；清理只针对文件
fn keep_file_item(it: &EsItem) -> bool {
    !it.filename.ends_with('\\')
}

fn es_list_all(es: &str, path: &str) -> Result<Vec<EsItem>, String> {
    let mut cmd = Command::new(es);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["-json", "-size", "-dm", "-path", path]);
    let out = cmd.output().map_err(|e| format!("无法运行 es.exe: {e}"))?;
    let text = decode_es_output(&out.stdout)?;
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let mut items = serde_json::from_str::<Vec<EsItem>>(&text)
        .map_err(|e| format!("解析 es.exe 输出失败: {e}"))?;
    items.retain(keep_file_item);
    Ok(items)
}

fn run_es_search(
    es: &str,
    query: &str,
    path: &str,
    limit: u32,
    sort: SortMode,
) -> Result<Vec<EsItem>, String> {
    let mut cmd = Command::new(es);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["-json", "-size", "-dm"]);
    if limit > 0 {
        cmd.args(["-n", &limit.to_string()]);
    }
    cmd.args(sort.args());
    if !path.trim().is_empty() {
        cmd.args(["-path", path.trim()]);
    }
    for term in split_query(query) {
        cmd.arg(term);
    }
    let out = cmd.output().map_err(|e| format!("无法运行 es.exe: {e}"))?;
    let text = decode_es_output(&out.stdout)?;
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let mut items = serde_json::from_str::<Vec<EsItem>>(&text).map_err(|e| {
        format!(
            "解析 es.exe 输出失败: {e}: {}",
            text.chars().take(120).collect::<String>()
        )
    })?;
    items.retain(keep_file_item);
    Ok(items)
}

fn resolve_es() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("EVCLEAN_ES") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        for dir in exe.ancestors().skip(1).take(6) {
            for cand in [dir.join("es.exe"), dir.join("diskclean").join("es.exe")] {
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let c = dir.join("es.exe");
            if c.is_file() {
                return Some(c);
            }
        }
    }
    None
}

fn resolve_everything() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("EVCLEAN_EVERYTHING") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        for dir in exe.ancestors().skip(1).take(6) {
            for cand in [
                dir.join("everything").join("Everything.exe"),
                dir.join("diskclean")
                    .join("everything")
                    .join("Everything.exe"),
            ] {
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

fn try_spawn_everything() -> bool {
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    if let Some(exe) = resolve_everything() {
        return Command::new(exe)
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .is_ok();
    }
    false
}

// ---------- 安全规则 ----------

fn normalize_for_check(path: &str) -> String {
    let raw = path.replace('/', "\\");
    let mut p = raw.as_str();
    if let Some(rest) = p.strip_prefix(r"\\?\") {
        p = rest;
    } else if let Some(rest) = p.strip_prefix(r"\\.\") {
        p = rest;
    }
    p.trim_end_matches('\\').to_lowercase()
}

fn protected_core(p: &str) -> bool {
    if p.len() <= 2 {
        return true; // 盘根 c:
    }
    if p.split('\\').any(|seg| seg == "..") {
        return true; // 含 .. 的路径一律保守拒绝
    }
    let rel = if p.len() >= 2 && p.as_bytes()[1] == b':' {
        match p.get(3..) {
            Some(r) => r.trim_start_matches('\\'),
            None => return true, // 盘符后不是合法 UTF-8 边界（如 C:用户），保守拒绝
        }
    } else {
        p
    };
    if rel == "users" {
        return true;
    }
    const BLOCKED: [&str; 8] = [
        "windows",
        "program files",
        "program files (x86)",
        "programdata\\microsoft",
        "system volume information",
        "$recycle.bin",
        "recovery",
        "boot",
    ];
    for b in BLOCKED {
        if rel == b || rel.starts_with(&format!("{b}\\")) {
            return true;
        }
    }
    if let Ok(home) = std::env::var("USERPROFILE") {
        if p == normalize_for_check(&home) {
            return true;
        }
    }
    let name = p.rsplit('\\').next().unwrap_or("");
    matches!(name, "pagefile.sys" | "hiberfil.sys" | "swapfile.sys")
}

fn is_protected(path: &str) -> bool {
    if protected_core(&normalize_for_check(path)) {
        return true;
    }
    // 对存在的路径再用 canonicalize 的解析结果查一遍（解 8.3 短名、符号链接）
    if let Ok(canon) = std::fs::canonicalize(path) {
        if protected_core(&normalize_for_check(&canon.to_string_lossy())) {
            return true;
        }
    }
    false
}

// ---------- Win32 FFI ----------

#[repr(C)]
struct ShFileOpStructW {
    hwnd: *mut core::ffi::c_void,
    w_func: u32,
    p_from: *const u16,
    p_to: *const u16,
    f_flags: u16,
    f_any_operations_aborted: i32,
    h_name_mappings: *mut core::ffi::c_void,
    lpsz_progress_title: *const u16,
}

#[repr(C)]
struct ShQueryRbInfo {
    cb_size: u32,
    size: i64,
    num_items: i64,
}

#[link(name = "shell32")]
extern "system" {
    fn SHFileOperationW(lp_file_op: *mut ShFileOpStructW) -> i32;
    fn SHQueryRecycleBinW(psz_root_path: *const u16, psh_query_rb_info: *mut ShQueryRbInfo) -> i32;
    fn SHEmptyRecycleBinW(
        hwnd: *mut core::ffi::c_void,
        psz_root_path: *const u16,
        dw_flags: u32,
    ) -> i32;
}

fn delete_path(path: &str, permanent: bool) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    let mut wide: Vec<u16> = std::ffi::OsStr::new(path).encode_wide().collect();
    wide.push(0);
    wide.push(0);
    let mut flags = FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI | FOF_NOCONFIRMMKDIR;
    if !permanent {
        flags |= FOF_ALLOWUNDO;
    }
    let mut op = ShFileOpStructW {
        hwnd: std::ptr::null_mut(),
        w_func: FO_DELETE,
        p_from: wide.as_ptr(),
        p_to: std::ptr::null(),
        f_flags: flags,
        f_any_operations_aborted: 0,
        h_name_mappings: std::ptr::null_mut(),
        lpsz_progress_title: std::ptr::null(),
    };
    let res = unsafe { SHFileOperationW(&mut op) };
    if res != 0 {
        return Err(format!("SHFileOperationW code={res}"));
    }
    if op.f_any_operations_aborted != 0 {
        return Err("操作被中止".to_string());
    }
    Ok(())
}

fn recycle_bin_info() -> (u64, usize) {
    let mut info = ShQueryRbInfo {
        cb_size: std::mem::size_of::<ShQueryRbInfo>() as u32,
        size: 0,
        num_items: 0,
    };
    let root: Vec<u16> = "C:\\".encode_utf16().chain(std::iter::once(0)).collect();
    let res = unsafe { SHQueryRecycleBinW(root.as_ptr(), &mut info) };
    if res == 0 {
        (info.size.max(0) as u64, info.num_items.max(0) as usize)
    } else {
        (0, 0)
    }
}

fn empty_recycle_bin() -> Result<(), String> {
    const SHERB_NOCONFIRMATION: u32 = 1;
    const SHERB_NOPROGRESSUI: u32 = 2;
    const SHERB_NOSOUND: u32 = 4;
    // 与 recycle_bin_info() 同一范围：只清 C 盘回收站（以前传 NULL 会清空所有盘符）
    let root: Vec<u16> = "C:\\".encode_utf16().chain(std::iter::once(0)).collect();
    let res = unsafe {
        SHEmptyRecycleBinW(
            std::ptr::null_mut(),
            root.as_ptr(),
            SHERB_NOCONFIRMATION | SHERB_NOPROGRESSUI | SHERB_NOSOUND,
        )
    };
    if res == 0 {
        Ok(())
    } else {
        Err(format!("清空回收站失败 code={res}"))
    }
}

// ---------- 文件身份与删除前复核 ----------

#[repr(C)]
struct ByHandleFileInformation {
    dw_file_attributes: u32,
    ft_creation_time: [u32; 2],
    ft_last_access_time: [u32; 2],
    ft_last_write_time: [u32; 2],
    dw_volume_serial_number: u32,
    n_file_size_high: u32,
    n_file_size_low: u32,
    n_number_of_links: u32,
    n_file_index_high: u32,
    n_file_index_low: u32,
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateFileW(
        lp_file_name: *const u16,
        dw_desired_access: u32,
        dw_share_mode: u32,
        lp_security_attributes: *mut core::ffi::c_void,
        dw_creation_disposition: u32,
        dw_flags_and_attributes: u32,
        h_template_file: *mut core::ffi::c_void,
    ) -> *mut core::ffi::c_void;
    fn GetFileInformationByHandle(
        h_file: *mut core::ffi::c_void,
        lp_file_information: *mut ByHandleFileInformation,
    ) -> i32;
    fn CloseHandle(h_object: *mut core::ffi::c_void) -> i32;
    fn GetDriveTypeW(lp_root_path_name: *const u16) -> u32;
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct FileId {
    volume: u32,
    index_high: u32,
    index_low: u32,
}

/// 一条被冻结的清理条目：扫描时的路径、大小、修改时间和文件 ID（卷 + 文件索引）
#[derive(Clone, Debug)]
struct FileEntry {
    path: String,
    size: u64,
    mtime_ft: i64,
    id: Option<FileId>,
}

fn system_time_to_ft(t: std::time::SystemTime) -> i64 {
    match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => {
            (d.as_secs() as i64 + 11_644_473_600) * 10_000_000 + (d.subsec_nanos() as i64 / 100)
        }
        Err(_) => 0,
    }
}

fn file_identity(path: &str) -> Option<FileId> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = std::ffi::OsStr::new(path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0x0080, // FILE_READ_ATTRIBUTES
            7,      // FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
            std::ptr::null_mut(),
            3,           // OPEN_EXISTING
            0x0200_0000, // FILE_FLAG_BACKUP_SEMANTICS
            std::ptr::null_mut(),
        )
    };
    let invalid = (-1isize) as *mut core::ffi::c_void;
    if handle.is_null() || handle == invalid {
        return None;
    }
    let mut info: ByHandleFileInformation = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
    unsafe { CloseHandle(handle) };
    if ok == 0 {
        return None;
    }
    Some(FileId {
        volume: info.dw_volume_serial_number,
        index_high: info.n_file_index_high,
        index_low: info.n_file_index_low,
    })
}

fn metadata_matches(entry: &FileEntry, meta: &std::fs::Metadata) -> bool {
    if meta.len() != entry.size {
        return false;
    }
    let Ok(mtime) = meta.modified() else {
        return false;
    };
    let ft = system_time_to_ft(mtime);
    if entry.mtime_ft > 0 && ft > 0 {
        // 给 FAT/exFAT 的 2 秒时间精度留余量
        if (ft - entry.mtime_ft).abs() > 20_000_000 {
            return false;
        }
    }
    true
}

/// 一键清理里明确要清理的系统子目录（这些在通用保护规则下会被拦，但属于安全清理目标）
fn is_safe_category_path(path: &str) -> bool {
    let p = normalize_for_check(path);
    if p.split('\\').any(|seg| seg == "..") {
        return false;
    }
    const ALLOW: [&str; 4] = [
        r"c:\windows\temp\",
        r"c:\windows\softwaredistribution\download\",
        r"c:\windows\logs\",
        r"c:\programdata\microsoft\windows\wer\",
    ];
    ALLOW.iter().any(|pre| p.starts_with(pre))
}

fn verify_entry(entry: &FileEntry, allow_category_paths: bool) -> Result<(), String> {
    let allowed_system = allow_category_paths && is_safe_category_path(&entry.path);
    if !allowed_system && is_protected(&entry.path) {
        return Err("受保护路径".to_string());
    }
    let meta = std::fs::metadata(&entry.path).map_err(|_| "文件不存在".to_string())?;
    if !meta.is_file() {
        return Err("不再是普通文件".to_string());
    }
    if !metadata_matches(entry, &meta) {
        return Err("文件大小或修改时间已变化".to_string());
    }
    if let Some(expected) = entry.id {
        match file_identity(&entry.path) {
            Some(cur) if cur == expected => {}
            Some(_) => return Err("文件身份已变化（被替换）".to_string()),
            None => return Err("无法复核文件身份".to_string()),
        }
    }
    Ok(())
}

fn drive_root_of(path: &str) -> Option<String> {
    let b = path.as_bytes();
    if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
        Some(format!("{}:\\", (b[0] as char).to_ascii_uppercase()))
    } else {
        None
    }
}

/// 只有固定磁盘上存在可用回收站时才允许「移入回收站」；否则跳过，绝不悄悄改成永久删除
fn recycle_available(path: &str) -> bool {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    let Some(root) = drive_root_of(path) else {
        return false;
    };
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(map) = cache.lock() {
        if let Some(&v) = map.get(&root) {
            return v;
        }
    }
    let wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
    let dtype = unsafe { GetDriveTypeW(wide.as_ptr()) };
    let ok = if dtype != 3 {
        // DRIVE_FIXED
        false
    } else {
        let mut info = ShQueryRbInfo {
            cb_size: std::mem::size_of::<ShQueryRbInfo>() as u32,
            size: 0,
            num_items: 0,
        };
        unsafe { SHQueryRecycleBinW(wide.as_ptr(), &mut info) == 0 }
    };
    if let Ok(mut map) = cache.lock() {
        map.insert(root, ok);
    }
    ok
}

fn verify_for_delete(
    entry: &FileEntry,
    permanent: bool,
    allow_category_paths: bool,
) -> Result<(), String> {
    verify_entry(entry, allow_category_paths)?;
    if !permanent && !recycle_available(&entry.path) {
        return Err("回收站不可用，已跳过（不会改成永久删除）".to_string());
    }
    Ok(())
}

fn dedup_categories(cats: &mut [CleanCat]) {
    let mut seen: HashSet<FileId> = HashSet::new();
    for cat in cats.iter_mut() {
        let mut kept = Vec::with_capacity(cat.files.len());
        let mut total = 0u64;
        for entry in cat.files.drain(..) {
            if let Some(id) = entry.id {
                if !seen.insert(id) {
                    continue;
                }
            }
            total += entry.size;
            kept.push(entry);
        }
        cat.files = kept;
        cat.size = total;
        cat.count = cat.files.len();
    }
}

fn finalize_categories(cats: &mut [CleanCat]) {
    let mut entries: Vec<&mut FileEntry> =
        cats.iter_mut().flat_map(|c| c.files.iter_mut()).collect();
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().min(8))
        .unwrap_or(4)
        .max(1);
    let chunk = entries.len().div_ceil(threads).max(1);
    std::thread::scope(|scope| {
        for part in entries.chunks_mut(chunk) {
            scope.spawn(move || {
                for e in part.iter_mut() {
                    e.id = file_identity(&e.path);
                }
            });
        }
    });
    dedup_categories(cats);
}

fn is_recycle_only(kind: &ApproveKind) -> bool {
    matches!(kind, ApproveKind::Clean(cats) if cats.len() == 1 && cats[0].special == CatSpecial::RecycleBin)
}

fn select_all_target(c: &CleanCat) -> bool {
    c.size > 0 && c.in_select_all
}

// ---------- 一键清理分类 ----------

#[derive(Clone, Copy, PartialEq, Eq)]
enum CatSpecial {
    None,
    RecycleBin,
}

#[derive(Clone)]
struct CleanCat {
    name: String,
    desc: String,
    size: u64,
    count: usize,
    files: Vec<FileEntry>,
    selected: bool,
    special: CatSpecial,
    /// 是否参与「全选」；旧备份等唯一副本不参与
    in_select_all: bool,
}

fn collect_from_root(
    es: &str,
    root: &Path,
    include: &[&str],
    exclude: &[&str],
    prefixes: &[&str],
) -> Result<(Vec<FileEntry>, u64), String> {
    if !root.exists() {
        return Ok((Vec::new(), 0));
    }
    let root_s = root.to_string_lossy().to_string();
    let items = es_list_all(es, &root_s)?;
    let mut files = Vec::new();
    let mut total = 0u64;
    for it in items {
        let low = it.filename.to_lowercase();
        if !exclude.is_empty() && exclude.iter().any(|e| low.contains(e)) {
            continue;
        }
        if !include.is_empty() && !include.iter().any(|e| low.contains(e)) {
            continue;
        }
        if !prefixes.is_empty() {
            let fname = low.rsplit('\\').next().unwrap_or("");
            if !prefixes.iter().any(|p| fname.starts_with(p)) {
                continue;
            }
        }
        let sz = it.size.unwrap_or(0);
        total += sz;
        files.push(FileEntry {
            path: it.filename,
            size: sz,
            mtime_ft: it.date_modified.unwrap_or(0),
            id: None,
        });
    }
    Ok((files, total))
}

fn collect_from_roots(
    es: &str,
    roots: &[PathBuf],
    include: &[&str],
    exclude: &[&str],
    prefixes: &[&str],
) -> Result<(Vec<FileEntry>, u64), String> {
    let mut all = Vec::new();
    let mut total = 0u64;
    for r in roots {
        let (files, sz) = collect_from_root(es, r, include, exclude, prefixes)?;
        all.extend(files);
        total += sz;
    }
    Ok((all, total))
}

fn old_backup_files(dir: &Path) -> (Vec<FileEntry>, u64) {
    // wecom-refresh 的 .bak 按 base.db / session.db / user.db 各保留最新一份，其余算旧备份
    let mut entries: Vec<(String, String, i64, u64)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_file() {
                continue;
            }
            let name = e.file_name().to_string_lossy().to_string();
            if !name.ends_with(".bak") {
                continue;
            }
            let key = name.split(".db.").next().unwrap_or("").to_string();
            let meta = e.metadata().ok();
            let mtime = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            let mtime_ft = system_time_to_ft(mtime);
            let size = meta.map(|m| m.len()).unwrap_or(0);
            entries.push((key, p.to_string_lossy().to_string(), mtime_ft, size));
        }
    }
    entries.sort_by_key(|e| std::cmp::Reverse(e.2)); // mtime desc
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::new();
    let mut total = 0u64;
    for (key, path, mtime_ft, size) in entries {
        if seen.insert(key) {
            continue; // 每类保留最新一份
        }
        total += size;
        out.push(FileEntry {
            path,
            size,
            mtime_ft,
            id: None,
        });
    }
    (out, total)
}

fn build_categories(es: &str) -> Result<Vec<CleanCat>, String> {
    let local = PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default());
    let roam = PathBuf::from(std::env::var("APPDATA").unwrap_or_default());
    let profile = PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default());

    // 先探一下 es.exe 是否可用，顺便能在 Everything 没跑时拉起便携版
    if let Err(e) = es_list_all(es, &local.join("Temp").to_string_lossy()) {
        if e.contains("没在运行") && try_spawn_everything() {
            return Err(
                "Everything 没在运行，已拉起便携版，首次建索引约 1 分钟，请稍后点「重新统计」"
                    .to_string(),
            );
        }
        return Err(e);
    }

    let mut cats: Vec<CleanCat> = Vec::new();
    let mut push =
        |name: &str, desc: &str, files: Vec<FileEntry>, size: u64, special: CatSpecial| {
            cats.push(CleanCat {
                name: name.to_string(),
                desc: desc.to_string(),
                size,
                count: files.len(),
                files,
                selected: false,
                special,
                in_select_all: true,
            });
        };

    // 1. 用户临时文件（%TEMP%），跳过正在用的 wecom-refresh
    let (f, s) = collect_from_roots(es, &[local.join("Temp")], &[], &["wecom-refresh"], &[])?;
    push(
        "用户临时文件（%TEMP%）",
        "程序运行产生的临时文件，可安全删除",
        f,
        s,
        CatSpecial::None,
    );

    // 2. 系统临时文件
    let (f, s) = collect_from_roots(es, &[PathBuf::from(r"C:\Windows\Temp")], &[], &[], &[])?;
    push(
        "系统临时文件（Windows\\Temp）",
        "系统临时文件夹，占用中的文件会自动跳过",
        f,
        s,
        CatSpecial::None,
    );

    // 3. Windows 更新缓存
    let (f, s) = collect_from_roots(
        es,
        &[PathBuf::from(r"C:\Windows\SoftwareDistribution\Download")],
        &[],
        &[],
        &[],
    )?;
    push(
        "Windows 更新缓存",
        "已下载的 Windows 更新安装包",
        f,
        s,
        CatSpecial::None,
    );

    // 4. 浏览器缓存（Chrome / Edge）
    let browser_roots = vec![
        local.join(r"Google\Chrome\User Data"),
        local.join(r"Microsoft\Edge\User Data"),
    ];
    let (f, s) = collect_from_roots(
        es,
        &browser_roots,
        &[
            "\\cache\\",
            "\\code cache\\",
            "\\gpucache\\",
            "\\dawn",
            "\\component_crx_cache\\",
        ],
        &[],
        &[],
    )?;
    push(
        "浏览器缓存（Chrome / Edge）",
        "网页和代码缓存，清理后首次打开网页略慢",
        f,
        s,
        CatSpecial::None,
    );

    // 5. 缩略图缓存
    let (f, s) = collect_from_roots(
        es,
        &[local.join(r"Microsoft\Windows\Explorer")],
        &[],
        &[],
        &["thumbcache_", "iconcache_"],
    )?;
    push(
        "缩略图缓存",
        "资源管理器的缩略图/图标缓存，会自动重建",
        f,
        s,
        CatSpecial::None,
    );

    // 6. 显卡着色器缓存
    let (f, s) = collect_from_roots(
        es,
        &[local.join("D3DSCache"), local.join(r"NVIDIA\DXCache")],
        &[],
        &[],
        &[],
    )?;
    push(
        "显卡着色器缓存",
        "DirectX / NVIDIA 着色器缓存，会自动重建",
        f,
        s,
        CatSpecial::None,
    );

    // 7. 系统日志与错误报告
    let (f, s) = collect_from_roots(
        es,
        &[
            PathBuf::from(r"C:\Windows\Logs"),
            PathBuf::from(r"C:\ProgramData\Microsoft\Windows\WER"),
        ],
        &[],
        &[],
        &[],
    )?;
    push(
        "系统日志与错误报告",
        "Windows 日志、错误报告，可安全删除",
        f,
        s,
        CatSpecial::None,
    );

    // 8. 开发工具缓存
    let dev_roots = vec![
        local.join(r"pnpm\store"),
        local.join(r"pnpm\package-manager-store"),
        profile.join(r".gradle\caches"),
        profile.join(r".cargo\registry"),
        local.join("npm-cache"),
        local.join(r"pip\Cache"),
        local.join("go-build"),
    ];
    let (f, s) = collect_from_roots(es, &dev_roots, &[], &[], &[])?;
    push(
        "开发工具缓存（pnpm / gradle / cargo / npm / pip / go）",
        "下次装包或构建时会重新下载；已装好的依赖不受影响",
        f,
        s,
        CatSpecial::None,
    );

    // 9. 应用日志与升级包
    let app_roots = vec![
        roam.join(r"Tencent\xwechat\log"),
        roam.join(r"Tencent\WXWork\Log"),
        roam.join(r"Tencent\WXWork\upgrade"),
        profile.join(r".workbuddy\logs"),
    ];
    let (f, s) = collect_from_roots(es, &app_roots, &[], &[], &[])?;
    push(
        "聊天软件 / 工具日志与升级包",
        "微信、企业微信等软件产生的诊断日志和升级包，可安全删除",
        f,
        s,
        CatSpecial::None,
    );

    // 10. wecom-refresh 旧备份（保留最新一份）；唯一副本，不参与全选
    let (f, s) = old_backup_files(&local.join(r"Temp\wecom-refresh\backups"));
    push(
        "旧备份文件（企业微信导出，保留最新一份）",
        "之前每次刷新留下的旧数据库备份，只保留最新的；需手动勾选",
        f,
        s,
        CatSpecial::None,
    );
    if let Some(last) = cats.last_mut() {
        last.in_select_all = false;
    }

    finalize_categories(&mut cats);
    cats.sort_by_key(|c| std::cmp::Reverse(c.size));
    Ok(cats)
}

fn recycle_bin_category() -> CleanCat {
    let (rb_size, rb_count) = recycle_bin_info();
    CleanCat {
        name: "回收站".to_string(),
        desc: "回收站里已删除的文件，清空后不可恢复".to_string(),
        size: rb_size,
        count: rb_count,
        files: Vec::new(),
        selected: false,
        special: CatSpecial::RecycleBin,
        in_select_all: false,
    }
}

// ---------- 消息 ----------

enum Msg {
    SearchDone(Result<Vec<EsItem>, String>),
    CatsScanned(Result<(Vec<CleanCat>, CleanCat), String>),
    PreflightFailed {
        count: usize,
        sample: Vec<String>,
    },
    ItemSkipped {
        path: String,
        reason: String,
    },
    DeleteItem {
        path: String,
        ok: bool,
        err: String,
    },
    CatProgress {
        name: String,
        done: usize,
        total: usize,
    },
    CatDone {
        name: String,
        ok: usize,
        failed: usize,
        bytes: u64,
        err: Option<String>,
    },
    DeleteDone {
        total: usize,
        ok: usize,
        failed: usize,
        bytes: u64,
    },
}

#[derive(PartialEq, Clone, Copy)]
enum Busy {
    Idle,
    Searching,
    Deleting,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Clean,
    Search,
}

enum ApproveKind {
    None,
    Search(Vec<EsItem>),
    /// 提交审批时对选中分类做快照，避免审批期间 cats 被重新统计后下标错位
    Clean(Vec<CleanCat>),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Step {
    Idle,
    AwaitingApproval,
    AwaitingSecondConfirm,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FlowEvent {
    Submit,
    Approve,
    Confirm,
    Cancel,
}

/// 审批状态机：提交 → 审批确认 → 二次确认 → 执行（回 Idle）。
/// 关键约束：Approve 不会直接执行清理，必须再经过一次 Confirm。
fn transition(step: Step, event: FlowEvent) -> Step {
    use FlowEvent::*;
    use Step::*;
    match (step, event) {
        (Idle, Submit) => AwaitingApproval,
        (AwaitingApproval, Approve) => AwaitingSecondConfirm,
        (AwaitingApproval, Cancel) => Idle,
        (AwaitingSecondConfirm, Confirm) => Idle,
        (AwaitingSecondConfirm, Cancel) => AwaitingApproval,
        (s, _) => s,
    }
}

const ACCENT: egui::Color32 = egui::Color32::from_rgb(37, 99, 235);
const DANGER: egui::Color32 = egui::Color32::from_rgb(220, 38, 38);

/// 日志/状态里描述清理结果的动词：永久删除或清空回收站才真正释放空间；移入回收站不释放
fn freed_verb(permanent: bool, is_recycle_bin_cat: bool) -> &'static str {
    if permanent || is_recycle_bin_cat {
        "释放"
    } else {
        "移入回收站"
    }
}

fn primary_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(
        egui::RichText::new(text.to_string())
            .size(16.0)
            .color(egui::Color32::WHITE),
    )
    .fill(ACCENT)
    .min_size(egui::vec2(156.0, 40.0))
}

fn danger_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(
        egui::RichText::new(text.to_string())
            .size(16.0)
            .color(egui::Color32::WHITE),
    )
    .fill(DANGER)
    .min_size(egui::vec2(164.0, 42.0))
}

struct App {
    es_path: Option<PathBuf>,
    tab: Tab,
    // Everything 搜索
    query: String,
    path_filter: String,
    limit: u32,
    sort: SortMode,
    items: Vec<EsItem>,
    selected: BTreeSet<usize>,
    auto_search_started: bool,
    // 一键清理
    cats: Vec<CleanCat>,
    recycle_bin: Option<CleanCat>,
    cats_loading: bool,
    // 通用
    status: String,
    notice: Option<String>,
    log: Vec<String>,
    busy: Busy,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    step: Step,
    approval_kind: ApproveKind,
    approval_rejected: usize,
    approval_permanent: bool,
    demo_mode: bool,
    demo_done: bool,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        setup_fonts(&cc.egui_ctx);
        setup_style(&cc.egui_ctx);
        let (tx, rx) = channel();
        let es_path = resolve_es();
        let status = if es_path.is_some() {
            "就绪".to_string()
        } else {
            "找不到 es.exe：请把它放到本程序同目录（或设 EVCLEAN_ES）".to_string()
        };
        let mut app = App {
            es_path,
            tab: Tab::Clean,
            query: "size:>200mb".to_string(),
            path_filter: String::new(),
            limit: 200,
            sort: SortMode::SizeDesc,
            items: Vec::new(),
            selected: BTreeSet::new(),
            auto_search_started: false,
            cats: Vec::new(),
            recycle_bin: None,
            cats_loading: false,
            status,
            notice: None,
            log: Vec::new(),
            busy: Busy::Idle,
            tx,
            rx,
            step: Step::Idle,
            approval_kind: ApproveKind::None,
            approval_rejected: 0,
            approval_permanent: false,
            demo_mode: std::env::var("EVCLEAN_DEMO").is_ok(),
            demo_done: false,
        };
        if app.es_path.is_some() {
            app.start_cats_scan(&cc.egui_ctx);
        }
        app
    }

    fn start_cats_scan(&mut self, ctx: &egui::Context) {
        if self.cats_loading || self.busy == Busy::Deleting {
            return;
        }
        let Some(es) = self.es_path.clone() else {
            self.status = "找不到 es.exe".to_string();
            return;
        };
        self.cats_loading = true;
        self.status = "正在统计各类可清理内容的大小…".to_string();
        let tx = self.tx.clone();
        let ctx2 = ctx.clone();
        std::thread::spawn(move || {
            let res = build_categories(es.to_string_lossy().as_ref())
                .map(|cats| (cats, recycle_bin_category()));
            let _ = tx.send(Msg::CatsScanned(res));
            ctx2.request_repaint();
        });
    }

    fn start_search(&mut self, ctx: &egui::Context) {
        if self.busy != Busy::Idle {
            return;
        }
        let Some(es) = self.es_path.clone() else {
            self.status = "找不到 es.exe".to_string();
            return;
        };
        self.auto_search_started = true;
        self.busy = Busy::Searching;
        self.status = "搜索中…".to_string();
        let tx = self.tx.clone();
        let ctx2 = ctx.clone();
        let query = self.query.clone();
        let path = self.path_filter.clone();
        let limit = self.limit;
        let sort = self.sort;
        std::thread::spawn(move || {
            let mut res = run_es_search(es.to_string_lossy().as_ref(), &query, &path, limit, sort);
            if let Err(e) = &res {
                if e.contains("没在运行") && try_spawn_everything() {
                    res = Err(format!(
                        "{e}。已拉起便携版 Everything，首次建索引需 ~1 分钟，请稍后重新搜索"
                    ));
                }
            }
            let _ = tx.send(Msg::SearchDone(res));
            ctx2.request_repaint();
        });
    }

    fn submit_search_selection(&mut self) {
        let mut items = Vec::new();
        let mut rejected = 0usize;
        for &i in &self.selected {
            if let Some(it) = self.items.get(i) {
                if is_protected(&it.filename) {
                    rejected += 1;
                } else {
                    items.push(it.clone());
                }
            }
        }
        if items.is_empty() {
            self.status = if rejected > 0 {
                format!("选中的 {rejected} 项都是系统/受保护路径，未提交")
            } else {
                "没有选中项".to_string()
            };
            return;
        }
        self.approval_kind = ApproveKind::Search(items);
        self.approval_rejected = rejected;
        self.step = transition(self.step, FlowEvent::Submit);
    }

    fn submit_cats_selection(&mut self) {
        // 对选中分类做快照（含文件清单），之后 cats 被重新统计也不影响这次审批/删除
        let cats: Vec<CleanCat> = self
            .cats
            .iter()
            .filter(|c| c.selected && c.size > 0)
            .cloned()
            .collect();
        if cats.is_empty() {
            self.status = "没有选中可清理的项目".to_string();
            return;
        }
        self.approval_kind = ApproveKind::Clean(cats);
        self.approval_rejected = 0;
        self.notice = None;
        self.step = transition(self.step, FlowEvent::Submit);
    }

    fn submit_recycle_bin(&mut self) {
        let Some(rb) = self.recycle_bin.clone() else {
            return;
        };
        if rb.size == 0 {
            self.status = "回收站已经是空的".to_string();
            return;
        }
        self.approval_kind = ApproveKind::Clean(vec![rb]);
        self.approval_rejected = 0;
        self.notice = None;
        self.step = transition(self.step, FlowEvent::Submit);
    }

    fn approve_and_delete(&mut self, ctx: &egui::Context) {
        self.step = Step::Idle;
        let kind = std::mem::replace(&mut self.approval_kind, ApproveKind::None);
        let permanent = self.approval_permanent;
        match kind {
            ApproveKind::Search(items) => {
                if items.is_empty() {
                    self.status = "没有可清理的文件".to_string();
                    return;
                }
                self.selected.clear();
                self.busy = Busy::Deleting;
                self.status = format!("正在复核并清理 {} 个文件…", items.len());
                let tx = self.tx.clone();
                let ctx2 = ctx.clone();
                std::thread::spawn(move || {
                    let entries: Vec<FileEntry> = items
                        .iter()
                        .map(|it| FileEntry {
                            path: it.filename.clone(),
                            size: it.size.unwrap_or(0),
                            mtime_ft: it.date_modified.unwrap_or(0),
                            id: file_identity(&it.filename),
                        })
                        .collect();
                    let mut bad: Vec<String> = Vec::new();
                    let mut valid = 0usize;
                    for e in &entries {
                        match verify_for_delete(e, permanent, false) {
                            Ok(()) => valid += 1,
                            Err(err) => bad.push(format!("{}：{err}", e.path)),
                        }
                    }
                    if valid == 0 && !bad.is_empty() {
                        let _ = tx.send(Msg::PreflightFailed {
                            count: bad.len(),
                            sample: bad.into_iter().take(10).collect(),
                        });
                        ctx2.request_repaint();
                        return;
                    }
                    let mut ok = 0usize;
                    let mut failed = 0usize;
                    let mut bytes = 0u64;
                    for e in &entries {
                        let res = match verify_for_delete(e, permanent, false) {
                            Ok(()) => delete_path(&e.path, permanent),
                            Err(err) => Err(err),
                        };
                        match res {
                            Ok(()) => {
                                ok += 1;
                                bytes += e.size;
                                let _ = tx.send(Msg::DeleteItem {
                                    path: e.path.clone(),
                                    ok: true,
                                    err: String::new(),
                                });
                            }
                            Err(err) => {
                                failed += 1;
                                let _ = tx.send(Msg::DeleteItem {
                                    path: e.path.clone(),
                                    ok: false,
                                    err,
                                });
                            }
                        }
                        ctx2.request_repaint();
                    }
                    let _ = tx.send(Msg::DeleteDone {
                        total: entries.len(),
                        ok,
                        failed,
                        bytes,
                    });
                    ctx2.request_repaint();
                });
            }
            ApproveKind::Clean(targets) => {
                if targets.is_empty() {
                    self.status = "没有可清理的项目".to_string();
                    return;
                }
                for cat in &targets {
                    if let Some(c) = self.cats.iter_mut().find(|c| c.name == cat.name) {
                        c.selected = false;
                    }
                }
                self.busy = Busy::Deleting;
                self.status = "正在复核文件是否变化…".to_string();
                let tx = self.tx.clone();
                let ctx2 = ctx.clone();
                std::thread::spawn(move || {
                    // 预检：统计仍然有效（身份/大小/修改时间/受保护规则都通过）的条目；
                    // 变化或不存在的文件会在下面逐个跳过，不会误删；只有全部无效才整批取消
                    let mut bad: Vec<String> = Vec::new();
                    let mut valid = 0usize;
                    for cat in &targets {
                        if cat.special == CatSpecial::RecycleBin {
                            let (cur_size, cur_count) = recycle_bin_info();
                            if cur_size != cat.size || cur_count != cat.count {
                                bad.push(format!(
                                    "回收站内容已变化（原 {} 项 / {}，现 {} 项 / {}），请重新确认",
                                    cat.count,
                                    human_size(cat.size),
                                    cur_count,
                                    human_size(cur_size)
                                ));
                            } else {
                                valid += 1;
                            }
                            continue;
                        }
                        for entry in &cat.files {
                            match verify_for_delete(entry, permanent, true) {
                                Ok(()) => valid += 1,
                                Err(e) => bad.push(format!("{}：{e}", entry.path)),
                            }
                        }
                    }
                    if valid == 0 && !bad.is_empty() {
                        let _ = tx.send(Msg::PreflightFailed {
                            count: bad.len(),
                            sample: bad.into_iter().take(10).collect(),
                        });
                        ctx2.request_repaint();
                        return;
                    }

                    let mut total_items = 0usize;
                    let mut ok_items = 0usize;
                    let mut failed_items = 0usize;
                    let mut bytes_total = 0u64;
                    for cat in &targets {
                        if cat.special == CatSpecial::RecycleBin {
                            let (cur_size, cur_count) = recycle_bin_info();
                            if cur_size != cat.size || cur_count != cat.count {
                                failed_items += cat.count;
                                total_items += cat.count;
                                let _ = tx.send(Msg::CatDone {
                                    name: cat.name.clone(),
                                    ok: 0,
                                    failed: cat.count,
                                    bytes: 0,
                                    err: Some("回收站内容已变化，请重新确认".to_string()),
                                });
                            } else {
                                match empty_recycle_bin() {
                                    Ok(()) => {
                                        ok_items += cat.count;
                                        bytes_total += cat.size;
                                        total_items += cat.count;
                                        let _ = tx.send(Msg::CatDone {
                                            name: cat.name.clone(),
                                            ok: cat.count,
                                            failed: 0,
                                            bytes: cat.size,
                                            err: None,
                                        });
                                    }
                                    Err(e) => {
                                        failed_items += cat.count;
                                        total_items += cat.count;
                                        let _ = tx.send(Msg::CatDone {
                                            name: cat.name.clone(),
                                            ok: 0,
                                            failed: cat.count,
                                            bytes: 0,
                                            err: Some(e),
                                        });
                                    }
                                }
                            }
                        } else {
                            let n = cat.files.len();
                            total_items += n;
                            let mut ok = 0usize;
                            let mut failed = 0usize;
                            let mut bytes = 0u64;
                            let mut skipped_logged = 0usize;
                            for (k, entry) in cat.files.iter().enumerate() {
                                let res = match verify_for_delete(entry, permanent, true) {
                                    Ok(()) => delete_path(&entry.path, permanent),
                                    Err(err) => Err(err),
                                };
                                match res {
                                    Ok(()) => {
                                        ok += 1;
                                        bytes += entry.size;
                                    }
                                    Err(err) => {
                                        failed += 1;
                                        if skipped_logged < 20 {
                                            skipped_logged += 1;
                                            let _ = tx.send(Msg::ItemSkipped {
                                                path: entry.path.clone(),
                                                reason: err,
                                            });
                                        }
                                    }
                                }
                                if k > 0 && k % 512 == 0 {
                                    let _ = tx.send(Msg::CatProgress {
                                        name: cat.name.clone(),
                                        done: k,
                                        total: n,
                                    });
                                    ctx2.request_repaint();
                                }
                            }
                            ok_items += ok;
                            failed_items += failed;
                            bytes_total += bytes;
                            let _ = tx.send(Msg::CatDone {
                                name: cat.name.clone(),
                                ok,
                                failed,
                                bytes,
                                err: None,
                            });
                        }
                        ctx2.request_repaint();
                    }
                    let _ = tx.send(Msg::DeleteDone {
                        total: total_items,
                        ok: ok_items,
                        failed: failed_items,
                        bytes: bytes_total,
                    });
                    ctx2.request_repaint();
                });
            }
            ApproveKind::None => {}
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::SearchDone(res) => {
                    self.busy = Busy::Idle;
                    match res {
                        Ok(items) => {
                            let total: u64 = items.iter().filter_map(|i| i.size).sum();
                            let n = items.len();
                            self.items = items;
                            self.selected.clear();
                            self.status = format!("找到 {n} 项，合计 {}", human_size(total));
                        }
                        Err(e) => {
                            self.status = format!("搜索失败: {e}");
                            self.log.push(format!("搜索失败: {e}"));
                        }
                    }
                }
                Msg::CatsScanned(res) => {
                    self.cats_loading = false;
                    match res {
                        Ok((cats, rb)) => {
                            let total: u64 = cats.iter().map(|c| c.size).sum();
                            self.cats = cats;
                            self.recycle_bin = Some(rb);
                            self.status = format!(
                                "共发现 {} 类可清理内容，逻辑大小合计 {}（回收站另计）",
                                self.cats.iter().filter(|c| c.size > 0).count(),
                                human_size(total)
                            );
                            // 演示模式（EVCLEAN_DEMO=1 打开审批弹窗；=2 打开二次确认弹窗），方便截图验证
                            if self.demo_mode && !self.demo_done {
                                self.demo_done = true;
                                for c in &mut self.cats {
                                    if select_all_target(c) {
                                        c.selected = true;
                                    }
                                }
                                self.submit_cats_selection();
                                if std::env::var("EVCLEAN_DEMO")
                                    .map(|v| v == "2")
                                    .unwrap_or(false)
                                {
                                    self.step = transition(self.step, FlowEvent::Approve);
                                }
                            }
                        }
                        Err(e) => {
                            self.status = format!("统计失败: {e}");
                            self.log.push(format!("统计失败: {e}"));
                        }
                    }
                }
                Msg::PreflightFailed { count, sample } => {
                    self.busy = Busy::Idle;
                    let msg = format!(
                        "删除前复核未通过：有 {count} 项文件已变化或受保护，未删除任何文件；请查看操作记录"
                    );
                    self.status = "清理已取消，未删除任何文件".to_string();
                    self.notice = Some(msg);
                    self.log.push(format!(
                        "删除前复核未通过：{count} 项变化/受保护，未执行删除"
                    ));
                    for s in sample {
                        self.log.push(format!("  {s}"));
                    }
                    // 复核没过通常意味着磁盘上有变化，自动重新统计一遍拿最新状态
                    self.start_cats_scan(ctx);
                }
                Msg::ItemSkipped { path, reason } => {
                    self.log.push(format!("跳过: {path} — {reason}"));
                }
                Msg::DeleteItem { path, ok, err } => {
                    if ok {
                        self.items.retain(|i| i.filename != path);
                        self.log.push(format!("已删除: {path}"));
                    } else {
                        self.log.push(format!("失败: {path} — {err}"));
                    }
                }
                Msg::CatProgress { name, done, total } => {
                    self.status = format!("正在清理「{name}」… {done}/{total}");
                }
                Msg::CatDone {
                    name,
                    ok,
                    failed,
                    bytes,
                    err,
                } => {
                    // 只有整类都成功才清零；有失败/跳过就保留，等自动重新统计后显示真实剩余
                    if ok > 0 && failed == 0 {
                        if let Some(c) = self.cats.iter_mut().find(|c| c.name == name) {
                            c.size = 0;
                            c.count = 0;
                            c.files.clear();
                            c.selected = false;
                        }
                        if let Some(rb) = self.recycle_bin.as_mut() {
                            if rb.name == name {
                                rb.size = 0;
                                rb.count = 0;
                                rb.files.clear();
                                rb.selected = false;
                            }
                        }
                    }
                    let line = match err {
                        Some(e) => format!("清理「{name}」失败: {e}"),
                        None => format!(
                            "已清理「{name}」: {} {}，成功 {ok} 项，失败 {failed} 项",
                            freed_verb(self.approval_permanent, name == "回收站"),
                            human_size(bytes)
                        ),
                    };
                    self.log.push(line);
                }
                Msg::DeleteDone {
                    total,
                    ok,
                    failed,
                    bytes,
                } => {
                    self.busy = Busy::Idle;
                    let verb = freed_verb(self.approval_permanent, false);
                    self.status = format!(
                        "清理完成: {verb} {}（按文件逻辑大小计），成功 {ok}/{total} 项，失败 {failed} 项",
                        human_size(bytes)
                    );
                    self.log.push(format!(
                        "清理完成: {verb} {}（按文件逻辑大小计），成功 {ok}/{total} 项，失败 {failed} 项",
                        human_size(bytes)
                    ));
                    // 清理后自动重新统计，加载最新状态（含回收站变化）
                    self.start_cats_scan(ctx);
                }
            }
        }
        if self.busy != Busy::Idle || self.cats_loading {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
    }

    // ---------- UI 片段 ----------

    fn ui_top(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::Panel::top("top").show(ui, |ui| {
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new("evclean 清理审批台")
                            .size(26.0)
                            .strong(),
                    );
                    ui.label(
                        egui::RichText::new("Everything 索引秒级体检 · 选好再审批 · 删前二次确认")
                            .weak()
                            .size(13.5),
                    );
                });
                ui.add_space(28.0);
                ui.selectable_value(
                    &mut self.tab,
                    Tab::Clean,
                    egui::RichText::new("一键清理").size(16.5),
                );
                ui.selectable_value(
                    &mut self.tab,
                    Tab::Search,
                    egui::RichText::new("Everything 搜索").size(16.5),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let info = match self.tab {
                        Tab::Clean => format!(
                            "可清理 {} 类 · 逻辑大小 {}",
                            self.cats.iter().filter(|c| c.size > 0).count(),
                            human_size(self.cats.iter().map(|c| c.size).sum::<u64>())
                        ),
                        Tab::Search => format!(
                            "Everything 搜索 · {} 项{}",
                            self.items.len(),
                            if self.busy == Busy::Searching {
                                " · 搜索中…"
                            } else {
                                ""
                            }
                        ),
                    };
                    ui.label(egui::RichText::new(info).weak().size(14.0));
                });
            });
            if self.tab == Tab::Search {
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    ui.label("搜索:");
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.query)
                            .desired_width(460.0)
                            .hint_text(
                                "Everything 语法，例如 size:>100mb ext:zip;exe dm:<2026-09-01",
                            ),
                    );
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui
                        .add_enabled(self.busy == Busy::Idle, egui::Button::new("搜索"))
                        .clicked()
                        || enter
                    {
                        self.start_search(ctx);
                    }
                    ui.separator();
                    if ui
                        .button("大文件")
                        .on_hover_text("size:>200mb，按大小排序")
                        .clicked()
                    {
                        self.query = "size:>200mb".to_string();
                        self.sort = SortMode::SizeDesc;
                        self.start_search(ctx);
                    }
                    if ui
                        .button("旧安装包/日志")
                        .on_hover_text(
                            "90 天前修改的大文件：zip/7z/rar/iso/msi/exe/dmp/log/tmp/bak/old",
                        )
                        .clicked()
                    {
                        let cutoff =
                            (chrono::Local::now() - chrono::Duration::days(90)).format("%Y-%m-%d");
                        self.query = format!(
                            "size:>50mb dm:<{cutoff} ext:iso;zip;7z;rar;msi;exe;dmp;log;tmp;bak;old"
                        );
                        self.start_search(ctx);
                    }
                    if ui
                        .button("压缩包/安装包")
                        .on_hover_text("size:>20mb ext:zip;7z;rar;iso;msi")
                        .clicked()
                    {
                        self.query = "size:>20mb ext:zip;7z;rar;iso;msi".to_string();
                        self.start_search(ctx);
                    }
                    if ui
                        .button("临时目录")
                        .on_hover_text("path=当前用户 Temp 且 size:>10mb")
                        .clicked()
                    {
                        self.query = "size:>10mb".to_string();
                        self.path_filter = std::env::var("LOCALAPPDATA")
                            .map(|v| format!("{v}\\Temp"))
                            .unwrap_or_default();
                        self.start_search(ctx);
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("路径(-path):");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.path_filter)
                            .desired_width(330.0)
                            .hint_text("留空=全部盘符，例如 C:\\Users\\<你>\\AppData\\Local\\Temp"),
                    );
                    ui.label("条数:");
                    ui.add(egui::DragValue::new(&mut self.limit).range(1..=50000));
                    ui.label("排序:");
                    egui::ComboBox::from_id_salt("sort")
                        .selected_text(self.sort.label())
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.sort,
                                SortMode::SizeDesc,
                                SortMode::SizeDesc.label(),
                            );
                            ui.selectable_value(
                                &mut self.sort,
                                SortMode::DateDesc,
                                SortMode::DateDesc.label(),
                            );
                            ui.selectable_value(
                                &mut self.sort,
                                SortMode::NameAsc,
                                SortMode::NameAsc.label(),
                            );
                        });
                    if ui.button("刷新").clicked() {
                        self.start_search(ctx);
                    }
                });
            }
            ui.add_space(4.0);
        });
    }

    fn ui_bottom(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("bottom").show(ui, |ui| {
            ui.add_space(4.0);
            match self.tab {
                Tab::Clean => {
                    let n = self.cats.iter().filter(|c| c.selected).count();
                    let bytes: u64 = self
                        .cats
                        .iter()
                        .filter(|c| c.selected)
                        .map(|c| c.size)
                        .sum();
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "已选 {n} 类 · 逻辑大小 {}",
                                human_size(bytes)
                            ))
                            .size(15.5)
                            .strong(),
                        );
                        ui.add_space(8.0);
                        if ui
                            .add_enabled(
                                self.busy == Busy::Idle && n > 0,
                                primary_button("提交审批 →"),
                            )
                            .clicked()
                        {
                            self.submit_cats_selection();
                        }
                        ui.add_space(4.0);
                        if ui.button("全选").clicked() {
                            for c in &mut self.cats {
                                if select_all_target(c) {
                                    c.selected = true;
                                }
                            }
                        }
                        if ui.button("清空选择").clicked() {
                            for c in &mut self.cats {
                                c.selected = false;
                            }
                        }
                        if ui.button("重新统计").clicked() {
                            self.start_cats_scan(ui.ctx());
                        }
                    });
                }
                Tab::Search => {
                    let sel_bytes: u64 = self
                        .selected
                        .iter()
                        .filter_map(|&i| self.items.get(i))
                        .filter_map(|i| i.size)
                        .sum();
                    let sel_n = self.selected.len();
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "已勾选 {sel_n} 项 / {}",
                                human_size(sel_bytes)
                            ))
                            .size(15.5)
                            .strong(),
                        );
                        ui.add_space(8.0);
                        if ui
                            .add_enabled(
                                self.busy == Busy::Idle && sel_n > 0,
                                primary_button("提交审批 →"),
                            )
                            .clicked()
                        {
                            self.submit_search_selection();
                        }
                        ui.add_space(4.0);
                        if ui.button("全选").clicked() {
                            self.selected = (0..self.items.len()).collect();
                        }
                        if ui.button("清空选择").clicked() {
                            self.selected.clear();
                        }
                    });
                }
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(&self.status).strong().size(15.0));
            });
            if let Some(notice) = &self.notice {
                ui.label(
                    egui::RichText::new(notice)
                        .strong()
                        .size(14.5)
                        .color(egui::Color32::from_rgb(200, 90, 0)),
                );
            }
            if !self.log.is_empty() {
                egui::CollapsingHeader::new(format!("操作记录 ({})", self.log.len()))
                    .default_open(self.notice.is_some())
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(120.0)
                            .show(ui, |ui| {
                                for line in &self.log {
                                    ui.label(egui::RichText::new(line).small().monospace());
                                }
                            });
                    });
            }
            ui.add_space(2.0);
        });
    }

    fn ui_cats(&mut self, ui: &mut egui::Ui) {
        if self.cats_loading {
            ui.add_space(24.0);
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("正在用 Everything 索引统计各类可清理内容的大小…");
            });
            return;
        }
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(
                    "勾选要清理的项目，点下面「提交审批」；审批通过后才会真正删除。",
                )
                .weak()
                .size(15.0),
            );
        });
        if let Some(rb) = self.recycle_bin.clone() {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("回收站（单独处理，不参与全选）")
                        .strong()
                        .size(15.5),
                );
                let rb_txt = if rb.size > 0 {
                    format!("{} · {} 项", human_size(rb.size), rb.count)
                } else {
                    "空".to_string()
                };
                ui.label(egui::RichText::new(rb_txt).monospace().size(15.0));
                ui.add_space(8.0);
                if ui
                    .add_enabled(
                        self.busy == Busy::Idle && rb.size > 0,
                        egui::Button::new("清空回收站…"),
                    )
                    .clicked()
                {
                    self.submit_recycle_bin();
                }
                ui.label(
                    egui::RichText::new("清空不可恢复，审批时会单独确认")
                        .weak()
                        .size(13.5),
                );
            });
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.add_sized([20.0, 18.0], egui::Label::new(""));
            ui.add_sized(
                [360.0, 18.0],
                egui::Label::new(egui::RichText::new("项目").weak().size(13.5)),
            );
            ui.add_sized(
                [100.0, 18.0],
                egui::Label::new(egui::RichText::new("逻辑大小").weak().size(13.5)),
            );
            ui.label(egui::RichText::new("说明").weak().size(13.5));
        });
        ui.separator();
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.cats.is_empty() {
                    ui.add_space(30.0);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            egui::RichText::new("还没有统计结果，点「重新统计」试试。").weak(),
                        );
                    });
                    return;
                }
                let total_all: u64 = self.cats.iter().map(|c| c.size).sum();
                let mut changes: Vec<(usize, bool)> = Vec::new();
                for i in 0..self.cats.len() {
                    let name = self.cats[i].name.clone();
                    let desc = self.cats[i].desc.clone();
                    let size = self.cats[i].size;
                    let count = self.cats[i].count;
                    let in_select_all = self.cats[i].in_select_all;
                    let mut sel = self.cats[i].selected;
                    ui.horizontal(|ui| {
                        if ui.checkbox(&mut sel, "").changed() {
                            changes.push((i, sel));
                        }
                        let name_color = if size == 0 {
                            egui::Color32::GRAY
                        } else {
                            ui.visuals().text_color()
                        };
                        ui.add_sized(
                            [360.0, 22.0],
                            egui::Label::new(
                                egui::RichText::new(&name)
                                    .strong()
                                    .size(16.5)
                                    .color(name_color),
                            ),
                        );
                        let size_txt = if size > 0 {
                            human_size(size)
                        } else {
                            "—".to_string()
                        };
                        ui.add_sized(
                            [100.0, 22.0],
                            egui::Label::new(egui::RichText::new(size_txt).monospace().size(16.5)),
                        );
                        let mut info = if count > 0 {
                            format!("{desc}（{count} 个文件）")
                        } else {
                            desc.clone()
                        };
                        if !in_select_all {
                            info.push_str("（不参与全选）");
                        }
                        ui.label(egui::RichText::new(info).weak().size(13.5));
                    });
                    ui.add_space(5.0);
                }
                for (i, s) in changes {
                    self.cats[i].selected = s;
                }
                ui.add_space(4.0);
                ui.separator();
                ui.horizontal(|ui| {
                    ui.add_sized([20.0, 22.0], egui::Label::new(""));
                    ui.add_sized(
                        [360.0, 22.0],
                        egui::Label::new(egui::RichText::new("合计").strong().size(16.5)),
                    );
                    ui.add_sized(
                        [100.0, 22.0],
                        egui::Label::new(
                            egui::RichText::new(human_size(total_all))
                                .monospace()
                                .size(16.5),
                        ),
                    );
                    ui.label(
                        egui::RichText::new("全部类别文件的逻辑大小（不等于实际释放空间）")
                            .weak()
                            .size(13.5),
                    );
                });
            });
    }

    fn ui_search_results(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("大小").weak());
            ui.add_space(150.0);
            ui.label(egui::RichText::new("修改日期").weak());
            ui.add_space(40.0);
            ui.label(egui::RichText::new("路径").weak());
        });
        ui.separator();
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for idx in 0..self.items.len() {
                    let it = &self.items[idx];
                    let mut checked = self.selected.contains(&idx);
                    ui.horizontal(|ui| {
                        if ui.checkbox(&mut checked, "").changed() {
                            if checked {
                                self.selected.insert(idx);
                            } else {
                                self.selected.remove(&idx);
                            }
                        }
                        let size_txt = format!("{:>12}", human_size(it.size.unwrap_or(0)));
                        ui.label(egui::RichText::new(size_txt).monospace());
                        let date = ft_to_date(it.date_modified.unwrap_or(0));
                        ui.label(egui::RichText::new(format!("{date:<10}")).monospace());
                        let protected = is_protected(&it.filename);
                        let mut rt = egui::RichText::new(&it.filename).monospace();
                        if protected {
                            rt = rt.color(egui::Color32::from_rgb(180, 120, 0));
                        }
                        ui.add(egui::Label::new(rt).truncate())
                            .on_hover_text(if protected {
                                format!("{}\n（受保护路径，提交审批时会被排除）", it.filename)
                            } else {
                                it.filename.clone()
                            });
                    });
                }
                if self.items.is_empty() && self.busy == Busy::Idle {
                    ui.add_space(40.0);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            egui::RichText::new(
                                "没有结果。输入 Everything 语法查询，或点上面的快捷按钮。",
                            )
                            .weak(),
                        );
                    });
                }
            });
    }

    fn ui_approval_modal(&mut self, ctx: &egui::Context) {
        if self.step != Step::AwaitingApproval {
            return;
        }
        let kind = std::mem::replace(&mut self.approval_kind, ApproveKind::None);
        let mut permanent = self.approval_permanent;
        let rejected = self.approval_rejected;
        let recycle_only = is_recycle_only(&kind);

        let mut lines: Vec<(String, u64)> = Vec::new();
        let mut total: u64 = 0;
        let mut search_items: Vec<EsItem> = Vec::new();
        let mut is_search = false;
        match &kind {
            ApproveKind::Clean(cats) => {
                for c in cats {
                    lines.push((c.name.clone(), c.size));
                    total += c.size;
                }
            }
            ApproveKind::Search(items) => {
                is_search = true;
                search_items = items.clone();
                total = items.iter().filter_map(|i| i.size).sum();
            }
            ApproveKind::None => {}
        }

        let mut do_approve = false;
        let mut do_reject = false;
        let resp = egui::Modal::new(egui::Id::unique("approval")).show(ctx, |ui| {
            ui.set_min_width(620.0);
            ui.label(egui::RichText::new("审批确认").size(24.0).strong());
            ui.add_space(8.0);
            if is_search {
                ui.label(
                    egui::RichText::new(format!(
                        "将清理 {} 个文件，合计 {}",
                        search_items.len(),
                        human_size(total)
                    ))
                    .size(16.5),
                );
                if rejected > 0 {
                    ui.label(
                        egui::RichText::new(format!(
                            "已自动排除 {rejected} 项系统/受保护路径，不会删除"
                        ))
                        .color(egui::Color32::from_rgb(180, 120, 0)),
                    );
                }
                ui.add_space(4.0);
                egui::CollapsingHeader::new(format!("查看文件清单（{} 项）", search_items.len()))
                    .default_open(false)
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(180.0)
                            .show(ui, |ui| {
                                for it in search_items.iter().take(300) {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "{}  {}",
                                            human_size(it.size.unwrap_or(0)),
                                            it.filename
                                        ))
                                        .small()
                                        .monospace(),
                                    );
                                }
                                if search_items.len() > 300 {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "… 其余 {} 项未列出",
                                            search_items.len() - 300
                                        ))
                                        .weak(),
                                    );
                                }
                            });
                    });
            } else {
                ui.label(
                    egui::RichText::new(format!(
                        "将清理以下 {} 类内容，逻辑大小合计 {}",
                        lines.len(),
                        human_size(total)
                    ))
                    .size(16.5),
                );
                ui.add_space(8.0);
                for (name, size) in &lines {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(name).strong().size(16.0));
                        ui.label(
                            egui::RichText::new(human_size(*size))
                                .monospace()
                                .size(15.5),
                        );
                    });
                }
            }
            ui.add_space(14.0);
            if recycle_only {
                ui.label(
                    egui::RichText::new("清理方式：清空回收站（永久删除，不可恢复）")
                        .strong()
                        .size(16.0)
                        .color(DANGER),
                );
            } else {
                ui.label(egui::RichText::new("清理方式").strong().size(15.0));
                ui.radio_value(
                    &mut permanent,
                    false,
                    "移入回收站（可恢复；不会立刻腾出空间，需要之后清空回收站）",
                );
                ui.radio_value(
                    &mut permanent,
                    true,
                    "永久删除（直接腾出空间，删了找不回来）",
                );
            }
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if ui.add(primary_button("批准，下一步 →")).clicked() {
                    do_approve = true;
                }
                ui.add_space(4.0);
                if ui.button(egui::RichText::new("驳回").size(15.5)).clicked() {
                    do_reject = true;
                }
            });
        });

        self.approval_permanent = permanent;
        self.approval_kind = kind;
        if do_approve {
            self.step = transition(self.step, FlowEvent::Approve);
        } else if do_reject || resp.should_close() {
            self.step = transition(self.step, FlowEvent::Cancel);
            self.approval_kind = ApproveKind::None;
            self.status = "审批已驳回，什么都没改".to_string();
        }
    }

    fn ui_confirm_modal(&mut self, ctx: &egui::Context) {
        if self.step != Step::AwaitingSecondConfirm {
            return;
        }
        let mut event: Option<FlowEvent> = None;
        let permanent = self.approval_permanent;
        let recycle_only = is_recycle_only(&self.approval_kind);
        let resp = egui::Modal::new(egui::Id::unique("confirm")).show(ctx, |ui| {
            ui.set_min_width(620.0);
            ui.label(egui::RichText::new("最后确认").size(24.0).strong());
            ui.add_space(8.0);
            ui.label(egui::RichText::new("这是最后一步：确认后立即清理，不能再撤销。").size(16.5));
            ui.add_space(8.0);
            match &self.approval_kind {
                ApproveKind::Clean(cats) => {
                    let total: u64 = cats.iter().map(|c| c.size).sum();
                    ui.label(
                        egui::RichText::new(format!(
                            "将清理 {} 类内容，逻辑大小合计 {}",
                            cats.len(),
                            human_size(total)
                        ))
                        .size(16.0)
                        .strong(),
                    );
                    for c in cats {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(&c.name).size(15.5));
                            ui.label(egui::RichText::new(human_size(c.size)).monospace());
                        });
                    }
                }
                ApproveKind::Search(items) => {
                    let total: u64 = items.iter().filter_map(|i| i.size).sum();
                    ui.label(
                        egui::RichText::new(format!(
                            "将清理 {} 个文件，合计 {}",
                            items.len(),
                            human_size(total)
                        ))
                        .size(16.0)
                        .strong(),
                    );
                }
                ApproveKind::None => {}
            }
            ui.add_space(10.0);
            if recycle_only {
                ui.label(
                    egui::RichText::new("删除方式：清空回收站（永久删除，不可恢复）")
                        .size(16.5)
                        .strong()
                        .color(DANGER),
                );
            } else if permanent {
                ui.label(
                    egui::RichText::new("删除方式：永久删除 —— 删除后找不回来")
                        .size(16.5)
                        .strong()
                        .color(DANGER),
                );
            } else {
                ui.label(
                    egui::RichText::new("删除方式：移入回收站（之后可清空回收站）")
                        .size(16.5)
                        .strong(),
                );
            }
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if ui.add(danger_button("确认清理")).clicked() {
                    event = Some(FlowEvent::Confirm);
                }
                ui.add_space(4.0);
                if ui
                    .add(
                        egui::Button::new(egui::RichText::new("返回修改").size(15.5))
                            .min_size(egui::vec2(110.0, 40.0)),
                    )
                    .clicked()
                {
                    event = Some(FlowEvent::Cancel);
                }
            });
        });
        if event.is_none() && resp.should_close() {
            event = Some(FlowEvent::Cancel);
        }
        match event {
            Some(FlowEvent::Confirm) => {
                self.step = transition(self.step, FlowEvent::Confirm);
                self.approve_and_delete(ctx);
            }
            Some(FlowEvent::Cancel) => {
                self.step = transition(self.step, FlowEvent::Cancel);
            }
            _ => {}
        }
    }
}

// ---------- UI ----------

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);

        // 第一次切到搜索页时自动跑一次默认查询
        if self.tab == Tab::Search && !self.auto_search_started && self.busy == Busy::Idle {
            self.start_search(&ctx);
        }

        self.ui_top(ui, &ctx);
        self.ui_bottom(ui);

        egui::CentralPanel::default().show(ui, |ui| match self.tab {
            Tab::Clean => self.ui_cats(ui),
            Tab::Search => self.ui_search_results(ui),
        });

        self.ui_approval_modal(&ctx);
        self.ui_confirm_modal(&ctx);
    }
}

// ---------- 测试 ----------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_paths() {
        assert!(is_protected("C:\\"));
        assert!(is_protected("C:\\Windows"));
        assert!(is_protected("C:\\Windows\\System32\\foo.dll"));
        assert!(is_protected("C:\\Program Files\\app\\a.exe"));
        assert!(is_protected("C:\\Program Files (x86)\\x"));
        assert!(is_protected("C:\\Users"));
        assert!(is_protected("C:\\pagefile.sys"));
        assert!(!is_protected("C:\\Users\\1\\AppData\\Local\\Temp\\cache"));
        assert!(!is_protected("C:\\Users\\1\\AppData\\Local\\Temp"));
        assert!(!is_protected("D:\\wechat_docs_pre20251214.tar.zst"));
        assert!(!is_protected("C:\\android\\sdk"));
    }

    #[test]
    fn query_split_keeps_tokens() {
        assert_eq!(
            split_query("size:>100mb ext:zip;exe dm:<2026-09-01"),
            vec!["size:>100mb", "ext:zip;exe", "dm:<2026-09-01"]
        );
        assert!(split_query("  ").is_empty());
    }

    #[test]
    fn size_format() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1024), "1 KB");
        assert_eq!(human_size(1024 * 1024), "1.0 MB");
        assert_eq!(human_size(1024 * 1024 * 1024), "1.00 GB");
    }

    #[test]
    fn filetime_to_date() {
        let ft = 13411699200i64 * 10_000_000;
        let d = ft_to_date(ft);
        assert!(
            d.starts_with("2026-01-01") || d.starts_with("2025-12-31"),
            "got {d}"
        );
        assert_eq!(ft_to_date(0), "?");
    }

    #[test]
    fn approval_requires_second_confirmation() {
        // 提交审批 -> 审批确认弹窗
        let s = transition(Step::Idle, FlowEvent::Submit);
        assert_eq!(s, Step::AwaitingApproval);
        // 点「批准，下一步」不会直接清理，而是进入二次确认
        let s = transition(s, FlowEvent::Approve);
        assert_eq!(s, Step::AwaitingSecondConfirm);
        // 二次确认点「确认清理」才真正执行并回到 Idle
        let s = transition(s, FlowEvent::Confirm);
        assert_eq!(s, Step::Idle);
    }

    #[test]
    fn second_confirmation_can_go_back_or_cancel() {
        // 二次确认点「返回修改」回到审批确认弹窗
        let s = transition(Step::AwaitingSecondConfirm, FlowEvent::Cancel);
        assert_eq!(s, Step::AwaitingApproval);
        // 审批确认弹窗点「驳回」回到 Idle
        assert_eq!(transition(s, FlowEvent::Cancel), Step::Idle);
        // 没提交时点批准/确认/取消都无效
        assert_eq!(transition(Step::Idle, FlowEvent::Approve), Step::Idle);
        assert_eq!(transition(Step::Idle, FlowEvent::Confirm), Step::Idle);
        assert_eq!(transition(Step::Idle, FlowEvent::Cancel), Step::Idle);
        // 没到二次确认时点确认不会执行
        assert_eq!(
            transition(Step::AwaitingApproval, FlowEvent::Confirm),
            Step::AwaitingApproval
        );
    }

    #[test]
    fn protected_paths_handle_weird_input() {
        // 盘符后紧跟中文（不是合法 UTF-8 边界）不能 panic，保守当受保护
        assert!(is_protected("C:用户"));
        // \\?\ 前缀和 .. 不能绕过保护
        assert!(is_protected("\\\\?\\C:\\Windows\\System32\\a.dll"));
        assert!(is_protected(
            "C:\\Users\\1\\AppData\\Local\\Temp\\..\\..\\..\\Windows\\a.dll"
        ));
        assert!(!is_protected("C:\\Users\\1\\AppData\\Local\\Temp\\cache"));
        assert!(!is_protected("C:\\android\\sdk"));
    }

    #[test]
    fn cleanup_verb_reflects_delete_mode() {
        // 永久删除才是「释放」
        assert_eq!(freed_verb(true, false), "释放");
        // 移入回收站不释放空间
        assert_eq!(freed_verb(false, false), "移入回收站");
        // 清空回收站这个分类本身就是释放空间
        assert_eq!(freed_verb(false, true), "释放");
    }

    fn test_cat(name: &str, files: Vec<FileEntry>) -> CleanCat {
        let size = files.iter().map(|f| f.size).sum();
        CleanCat {
            name: name.to_string(),
            desc: String::new(),
            size,
            count: files.len(),
            files,
            selected: false,
            special: CatSpecial::None,
            in_select_all: true,
        }
    }

    #[test]
    fn dedup_by_file_identity_keeps_one_copy() {
        let id = FileId {
            volume: 1,
            index_high: 2,
            index_low: 3,
        };
        let entry = |path: &str, size: u64, id: Option<FileId>| FileEntry {
            path: path.to_string(),
            size,
            mtime_ft: 0,
            id,
        };
        let mut cats = vec![
            test_cat("A", vec![entry("a", 100, Some(id))]),
            test_cat("B", vec![entry("b", 100, Some(id)), entry("c", 50, None)]),
        ];
        dedup_categories(&mut cats);
        assert_eq!((cats[0].size, cats[0].count), (100, 1));
        assert_eq!((cats[1].size, cats[1].count), (50, 1));
        assert_eq!(cats[1].files[0].path, "c");
    }

    #[test]
    fn verify_entry_detects_replaced_file() {
        let dir = std::env::temp_dir().join(format!("evclean-verify-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.bin");
        std::fs::write(&p, b"hello").unwrap();
        let path = p.to_string_lossy().to_string();
        let meta = std::fs::metadata(&p).unwrap();
        let entry = FileEntry {
            path: path.clone(),
            size: meta.len(),
            mtime_ft: system_time_to_ft(meta.modified().unwrap()),
            id: file_identity(&path),
        };
        assert!(entry.id.is_some());
        assert!(verify_entry(&entry, false).is_ok());

        // 换成同路径、同大小的新文件：文件身份变了，必须拒绝
        std::fs::remove_file(&p).unwrap();
        std::fs::write(&p, b"world").unwrap();
        let err = verify_entry(&entry, false).unwrap_err();
        assert!(err.contains("身份") || err.contains("变化"), "got {err}");

        // 文件被删掉也要拒绝
        std::fs::remove_file(&p).unwrap();
        assert!(verify_entry(&entry, false).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recycle_bin_is_handled_separately() {
        let rb = CleanCat {
            name: "回收站".to_string(),
            desc: String::new(),
            size: 10,
            count: 1,
            files: vec![],
            selected: false,
            special: CatSpecial::RecycleBin,
            in_select_all: false,
        };
        assert!(is_recycle_only(&ApproveKind::Clean(vec![rb.clone()])));
        assert!(!select_all_target(&rb));

        let normal = CleanCat {
            name: "缓存".to_string(),
            size: 10,
            count: 1,
            special: CatSpecial::None,
            in_select_all: true,
            ..rb.clone()
        };
        assert!(!is_recycle_only(&ApproveKind::Clean(vec![normal.clone()])));
        assert!(select_all_target(&normal));

        let old_backup = CleanCat {
            in_select_all: false,
            ..normal.clone()
        };
        assert!(!select_all_target(&old_backup));
    }

    #[test]
    fn drive_root_parsing() {
        assert_eq!(drive_root_of(r"C:\Users\a"), Some(r"C:\".to_string()));
        assert_eq!(drive_root_of(r"\\server\share\a"), None);
        assert_eq!(drive_root_of("relative/path"), None);
    }

    #[test]
    fn es_directory_entries_are_filtered() {
        let dir = EsItem {
            filename: r"C:\Temp\sub\".to_string(),
            size: None,
            date_modified: None,
        };
        let file = EsItem {
            filename: r"C:\Temp\a.tmp".to_string(),
            size: Some(10),
            date_modified: Some(1),
        };
        assert!(!keep_file_item(&dir));
        assert!(keep_file_item(&file));
    }

    #[test]
    fn category_safe_paths_allow_only_known_windows_subdirs() {
        assert!(is_safe_category_path(r"C:\Windows\Temp\a.tmp"));
        assert!(is_safe_category_path(
            r"C:\Windows\SoftwareDistribution\Download\x.cab"
        ));
        assert!(is_safe_category_path(r"C:\Windows\Logs\CBS\a.log"));
        assert!(is_safe_category_path(
            r"C:\ProgramData\Microsoft\Windows\WER\Report\a.wer"
        ));
        assert!(!is_safe_category_path(r"C:\Windows\System32\a.dll"));
        assert!(!is_safe_category_path(r"C:\Windows\Temp\..\System32\a.dll"));
        assert!(!is_safe_category_path(r"C:\Users\a\file"));
    }
}
