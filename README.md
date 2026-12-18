# evclean — 用 Everything 索引做秒级磁盘体检与清理

`evclean.py` 是一个单文件 Python 工具（只用标准库），靠 [Everything](https://www.voidtools.com/)（voidtools）的 NTFS 索引 + 官方命令行 `es.exe` 做全盘查询。

## 下载 v0.0.4

Windows x64 安装包在 [Releases](https://github.com/SxLiuYu/evclean/releases) 页面：`evclean-v0.0.4-windows-x64.zip`，内含 `evclean.py`、`evclean-gui.exe`、`README.md`。

本仓库不附带第三方二进制（Everything、`es.exe`），需要自己从 [voidtools](https://www.voidtools.com/) 下载；把 `es.exe` 放到与 `evclean.py` / `evclean-gui.exe` 相同的目录即可。CLI 需要 Python 3.10+，GUI 是独立 exe、不需要 Python。

## 和 MangoDisk 的分工

| | MangoDisk CLI (7.2k★) | evclean（本工具） |
|---|---|---|
| 扫描方式 | 自己遍历目录 + 175 条清理规则 | Everything MFT 索引，不遍历磁盘 |
| 速度 | 实测 43 秒/次 | 实测 0.06–0.3 秒/次查询 |
| 强项 | 已知安全缓存规则（pnpm/gradle/huggingface/微信日志/Temp…）、风险分级、dry-run | 全盘大文件排行、目录占用聚合、老旧安装包/压缩包/日志候选、任意 Everything 语法 |
| 弱项 | 只扫规则路径，找不到规则外散落大文件 | 只有元数据（名/路径/大小/时间），没有安全规则，哪些能删要人判断 |

两者互补：**缓存类清理交给 MangoDisk，大文件发现和体检交给 evclean**。

## 依赖

1. Everything（voidtools）已安装并运行；建议把 Everything 服务 `Everything`（`Everything.exe -svc`）设为自动启动——普通权限的 Everything 靠它读 NTFS 索引，`es.exe` 才能和它 IPC。
2. `es.exe`（官方命令行工具）放在 `evclean.py` / `evclean-gui.exe` 同目录（或 PATH）；也可用 `--es` / 环境变量 `EVCLEAN_ES` 指定其他路径。
3. 可选：便携版 Everything 放到 `everything\Everything.exe`（配 `run_as_admin=0` 的 ini）。`es.exe` 连不上 Everything 时，程序会用普通权限自动拉起它（冷启动重建索引约 60 秒，之后秒回）；路径可用 `EVCLEAN_EVERYTHING` 覆盖。
4. 注意：**管理员权限的 Everything 会屏蔽普通权限 `es.exe` 的 IPC**（Error 8）。如果已安装的 Everything 的 ini 里是 `run_as_admin=1`，从开始菜单启动它会弹 UAC 并以管理员运行；先退出那个 Everything，再重跑 evclean（它会拉起普通权限的便携版），或者用管理员 PowerShell 把 `C:\Program Files\Everything\Everything.ini` 的 `run_as_admin=1` 改成 `0` 后重启 Everything。

> 如果运行时报 `es.exe 连不上 Everything` 且等了一会儿仍失败，手动启动 Everything 即可（托盘有图标就行）。

## 用法

```bash
python -I evclean.py audit --path C:\                 # 一站式体检：磁盘 + 大文件 + 目录占用 + 老旧候选
python -I evclean.py top --min-size 200mb --limit 25  # 全盘最大文件排行
python -I evclean.py dirs --path C:\ --depth 2 --limit 20   # 目录占用 Top（按深度聚合）
python -I evclean.py junk --days 90 --min-size 50mb   # 老旧安装包/压缩包/日志/临时文件候选
python -I evclean.py clean --paths to_delete.txt      # 预览（dry-run，不改任何东西）
python -I evclean.py clean --paths to_delete.txt --apply   # 真正移入回收站（可恢复）
```

- 所有子命令都支持 `--json`（`clean` 也支持）。
- `clean --paths` 文件一行一个路径，`#` 开头是注释；`--paths -` 从 stdin 读。
- `clean` 默认 **dry-run**，加 `--apply` 才动；默认删除走 Windows 回收站（`SHFileOperationW` + `FOF_ALLOWUNDO`），可恢复。注意：**移入回收站并不释放磁盘空间**（文件还在 `C:\$Recycle.Bin`），且超过回收站配额的部分会被永久删除；想直接释放空间（缓存/日志类）用 `--apply --permanent`（不进回收站、直接删）。清完回收站或 `--permanent` 后空间才真正回来。
- 保护路径（拒绝操作，除非 `--force`）：各盘根目录、`Windows`、`Program Files*`、`ProgramData\Microsoft`、`System Volume Information`、`$Recycle.Bin`、`Recovery`、`Boot`、`\Users` 根、当前用户主目录、`pagefile.sys`/`hiberfil.sys`/`swapfile.sys`。
- `junk` 默认跳过系统目录和 `node_modules` / `site-packages` / `preinstalled-tools`（避免把已安装程序的 exe 当候选）；`--all` 不跳过。

## 实测（Windows 10，2026-12-17）

- 查询全盘 `size:>200mb` 最大文件：0.2 秒
- `dirs --depth 1`：只统计 >10MB 的文件，3,732 个文件共 325.9GB
- `junk --days 90 --min-size 50mb`：83 个候选、9.7GB（含 atlassian-confluence zip 697MB、各种旧安装包/日志）
- 实际清理一次 C 盘：可用空间 1.2 GB → 32.1 GB（旧备份 18GB、pnpm/gradle/cargo 缓存、微信/企微日志与升级包等；详见提交记录/发布说明）
- MangoDisk CLI 只读扫描：43 秒，175 条规则命中 35 条，可清理 41.7GB，推荐 11.9GB

## 图形界面 evclean-gui（Rust / egui）

`evclean-gui.exe`（Release 包内；源码在 `gui/`，Rust + eframe/egui 0.38）。

- 两个页签：**一键清理**（默认）和 **Everything 搜索**。
- 一键清理：用 Everything 索引把清理项按人话分类列出来——用户临时文件（%TEMP%）、系统临时文件、Windows 更新缓存、浏览器缓存（Chrome/Edge）、缩略图缓存、显卡着色器缓存、系统日志与错误报告（Windows\Logs、WER）、开发工具缓存（pnpm/gradle/cargo/npm/pip/go）、聊天软件/工具日志与升级包、旧备份文件（wecom-refresh，保留最新一份）——每项显示逻辑大小和文件数，表格末尾有「合计」行，勾选后提交审批（默认全不勾选）。旧备份属于唯一副本，不参与「全选」。
- 回收站单独放在列表上方，不参与一键清理的全选，只能通过「清空回收站…」按钮单独审批；审批弹窗会明确写「清空回收站（永久删除，不可恢复）」。
- 大小显示的是**逻辑大小**（文件大小之和，不是实际释放空间），并按卷号 + 文件 ID 对硬链接去重；移入回收站不会立刻释放空间。
- 清理完成后自动重新统计分类和回收站（删除前复核取消时也会自动重新统计）。
- 一键清理里的系统安全子目录（Windows\Temp、SoftwareDistribution\Download、Windows\Logs、WER）按白名单放行；预检按文件逐个复核，变化/不存在的文件跳过，只有全部无效才整批取消，失败时界面显示提示并自动展开操作记录。
- 删除前复核：扫描时冻结每个文件的路径、大小、修改时间和文件 ID；最终确认后先整批复核，任何一项变化/受保护/文件被替换都会取消整批、一个文件都不删；逐个删除前还会再复核一次。回收站不可用（非固定盘或查询失败）时跳过该文件，不会改成永久删除。
- 调 es.exe 用 `CREATE_NO_WINDOW`，不会闪控制台黑窗。
- 审批是**两步**：① 审批确认弹窗（列出分类与逻辑大小，选「移入回收站」或「永久删除」）→ 点「批准，下一步 →」；② 最后确认弹窗 → 点红色「确认清理」才真正执行；二次确认页可以「返回修改」退回第一步，弹窗外点击或 Esc 等于取消。状态机有单测覆盖（`cargo test`，14 passed）。
- Everything 搜索页：Everything 语法搜索、路径过滤、条数、排序、快捷预设（大文件/旧安装包日志/压缩包/临时目录），结果里系统/受保护路径标黄并在提交时自动排除；审批弹窗只显示数量/合计，文件清单折叠在「查看文件清单」里。
- 受保护路径（与 evclean.py 一致）：盘根、Windows、Program Files*、ProgramData\Microsoft、System Volume Information、$Recycle.Bin、Recovery、Boot、\Users 根、当前用户主目录、pagefile/hiberfil/swapfile。
- 找不到 es.exe 时依次找 exe 同目录 / 上级目录 / PATH（也可用环境变量 `EVCLEAN_ES`）；Everything 没在运行时会拉起 `everything\Everything.exe`（普通权限，可用 `EVCLEAN_EVERYTHING` 覆盖）。
- 环境变量 `EVCLEAN_DEMO=1` / `=2`：演示模式，自动全选并打开「审批确认」/「最后确认」弹窗（截图/走查用，不会真的删除）。
- 构建：`cd gui && cargo build --release`。
- 实机截图：`gui_shot6.png`（审批确认）、`gui_shot7.png`（最后确认）、`gui_shot8.png`（修复后的分类列表与合计行）。

## 已知局限

- Everything 索引只是元数据快照：刚删/刚建的文件在索引刷新前可能不准；`clean` 会检查路径是否真的存在。
- Everything 索引里 junction/硬链接可能出现多个路径；CLI 的 `dirs` 聚合会重复计数。GUI 的分类按卷号 + 文件 ID 去重，显示的仍是文件逻辑大小（不是分配字节/实际占用，压缩、稀疏、簇对齐会带来偏差）。
- `dirs` 只统计 ≥ `--min-file-size` 的文件（默认 10MB），大量小文件不会被统计进去。
- Everything 1.4 的日期查询精度到天（`dm:<YYYY-MM-DD`），`dm:2025-06-01` 这种单日也有用，但 1.5 才有 `dmdate:`/`dmday:` 等函数。
- es.exe 的 JSON 输出在中文 Windows 上是 GBK（ANSI）编码，工具已做自动解码。
- 回收站不可用（如部分网络盘）时 GUI 会跳过该文件、不会改成永久删除；CLI 的 `FOF_ALLOWUNDO` 仍可能退化为永久删除，注意。
- es.exe 的组合查询要把每个词作为独立参数传（`es.exe size:>1mb ext:zip`），合成一个带空格的字符串会被当成字面文件名、结果恒为 0——工具内部已按词分开传。
- Everything 1.4 日期查询可用 `dm:2025`、`dm:2025-06`、`dm:<2025-06-01`、`dm:2024..2025`；`dm:lastyear` 之类在 1.4 无效。
- 冷启动（Everything 没在跑，由本工具拉起）第一次查询要等约 60 秒建索引，之后 0.2 秒级。
