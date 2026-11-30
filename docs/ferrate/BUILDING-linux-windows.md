# Ferrate 在 Linux 與 Windows 上的建置與測試

這份文件給要在 Linux 或 Windows 上第一次建置、執行、打包並測試 Ferrate 的人。Ferrate 至今只在
macOS (Apple Silicon) 上開發與執行過。**Linux 與 Windows 版從未在真機上執行過**：只做過從 macOS
交叉的 `cargo check`（型別檢查，見最後一節），沒有連結、沒有執行、沒有跑過任何測試。請把第一次
建置當成移植的第一步，而不是發行。

決策紀錄：`docs/decisions/0046-linux-windows-port.md`（外層 repo）。

## 0. 取得原始碼（兩個系統都一樣）

Ferrate 的 `Cargo.toml` 用 `[patch.crates-io] surfman = { path = "../third_party/surfman" }`，
所以 **servo fork 旁邊必須有 `third_party/surfman`**，目錄結構要和 macOS 上相同：

```
browser/
  servo/          <- 這個 repo（branch ferrate）
  third_party/
    surfman/      <- Ferrate 修改過的 surfman 0.14.0
```

把整個 `browser/` 目錄（至少 `servo/` 與 `third_party/surfman/`）複製到新機器。只有 servo fork
時，可以用 crates.io 的 surfman 0.14.0 代替：Ferrate 對 surfman 的修改全在 macOS 專用的
`io_surface` 程式碼裡，Linux/Windows 編譯的是完全相同的程式碼。

```sh
mkdir -p ../third_party
curl -sSfL https://static.crates.io/crates/surfman/surfman-0.14.0.crate | tar xz -C ../third_party
mv ../third_party/surfman-0.14.0 ../third_party/surfman
```

（`.github/workflows/ferrate-desktop.yml` 就是這樣做的。）

## 1. Linux

### 前置需求

- x86_64。`aarch64` Linux 可以建置，但**沒有內容程序沙箱**（gaol 只支援 x86_64），見已知缺口。
- `./mach bootstrap` 支援的發行版：Ubuntu / Debian / Linux Mint / Pop!_OS / KDE neon / elementary、
  Fedora / CentOS、Arch / EndeavourOS / Artix、Void、NixOS（用 `nix-shell`）。測試首選 **Ubuntu 24.04**。
- 約 60 GB 磁碟、16 GB 以上記憶體（release 建置 SpiderMonkey 與 script crate 很吃記憶體）。
- `curl`、`git`、`python3`；其餘由 bootstrap 安裝（rustup、uv、clang、GStreamer 開發套件等）。

### 建置

```sh
cd browser/servo
./mach bootstrap          # 用 sudo 安裝 apt/dnf/pacman 套件，含 GStreamer 與 libva
./mach build --release    # 約 30–90 分鐘
```

- Linux 不會像 macOS 那樣用 PGO 從原始碼建 SpiderMonkey（`command_base.py` 只在 darwin 上這麼做），
  而是下載 mozjs 的預建封存檔，所以 JS 效能會比 macOS 版低一些，這是預期的。
- 硬體解碼需要 VA-API：`sudo apt install gstreamer1.0-vaapi gstreamer1.0-plugins-bad libva-drm2 vainfo`
  （Intel 另裝 `intel-media-va-driver-non-free`，AMD 用 `mesa-va-drivers`）。用 `vainfo` 確認驅動。
- AV1：裝 `gstreamer1.0-plugins-rs`（`dav1ddec`）或確認 `gst-inspect-1.0 av1dec` 存在。

### 執行

```sh
./mach run --release                     # 或直接執行
./target/release/servoshell
./target/release/servoshell --config-dir /tmp/ferrate-test https://example.org   # 拋棄式 profile
WAYLAND_DISPLAY= ./target/release/servoshell    # 強制 X11 (XWayland)
```

### 打包

```sh
./mach package --release
# -> target/release/ferrate.tar.gz，內含 ferrate/servoshell 與 ferrate/resources/
```

tarball 不含 GStreamer：執行的機器要裝發行版的 GStreamer（`gstreamer1.0-plugins-{base,good,bad}`、
`gstreamer1.0-libav`）。選單項目與預設瀏覽器：

```sh
tar xzf ferrate.tar.gz && cd ferrate
mkdir -p ~/.local/share/applications ~/.local/share/icons/hicolor/scalable/apps
sed "s#FERRATE_DIR#$PWD#g" resources/org.ferrate.Ferrate.desktop > ~/.local/share/applications/org.ferrate.Ferrate.desktop
cp resources/ferrate.svg ~/.local/share/icons/hicolor/scalable/apps/org.ferrate.Ferrate.svg
update-desktop-database ~/.local/share/applications
xdg-settings set default-web-browser org.ferrate.Ferrate.desktop   # 可選
```

視窗的 Wayland app id / X11 `WM_CLASS` 是 `org.ferrate.Ferrate`，和 desktop 檔名一致，工作列才會
用正確的圖示把視窗歸在一起。沒有 .deb / .rpm / AppImage / Flatpak（上游也沒有）。

### 檔案位置

| 內容 | 位置 |
|---|---|
| Profile（prefs.json、session.json、places.sqlite、downloads.json、containers/、updates/） | `$XDG_CONFIG_HOME/ferrate/default`（預設 `~/.config/ferrate/default`） |
| HTTP 磁碟快取 `cache.sqlite3` | `$XDG_CACHE_HOME/ferrate/default`（預設 `~/.cache/ferrate/default`）；用 `--config-dir` 時放在該目錄 |
| 下載 | XDG 下載資料夾（`xdg-user-dir DOWNLOAD`），沒有就 `~/Downloads` |
| 記錄 | stderr。`RUST_LOG=info ./target/release/servoshell 2> ferrate.log` |

## 2. Windows

### 前置需求

- Windows 11 x64（Windows 10 也行），約 80 GB 磁碟（NTFS，路徑盡量短，例如 `C:\src\browser\servo`）。
- Visual Studio 2022（Community 或 Build Tools），勾選 **「使用 C++ 的桌面開發」** 工作負載，含
  MSVC v143 x64/x86 build tools 與 Windows 11 SDK。
- Git for Windows（`git config --global core.autocrlf false` 再 clone/複製）。
- rustup（https://rustup.rs，選 `x86_64-pc-windows-msvc`）；`rust-toolchain.toml` 會自動裝正確版本。
- Python 3.11 與 uv：`winget install astral-sh.uv Python.Python.3.11`。
- `.\mach bootstrap` 會用 winget 安裝 LLVM、CMake、Ninja、WiX，並安裝 GStreamer 1.22.8 MSVC
  runtime + devel（到 `C:\Program Files\gstreamer`，需要系統管理員確認）。

### 建置與執行（PowerShell，在 `browser\servo`）

```powershell
.\mach bootstrap
# 關掉再開一個終端機，讓 LLVM / GStreamer 的 PATH 生效
.\mach build --release
.\mach run --release
# 直接執行需要 GStreamer 的 DLL 在 PATH 上：
$env:PATH = "C:\Program Files\gstreamer\1.0\msvc_x86_64\bin;$env:PATH"
.\target\release\servoshell.exe --config-dir $env:TEMP\ferrate-test https://example.org
```

- 若 `libclang` 找不到：`$env:LIBCLANG_PATH = "C:\Program Files\LLVM\bin"`。
- Windows 預設不用 jemalloc，也不建 SpiderMonkey PGO，和上游相同。

### 打包

```powershell
.\mach package --release
# -> target\release\msi\FerrateSetup.exe（WiX bundle，內含 MSI）與 target\release\msi\Ferrate.zip
.\mach install --release   # 執行 FerrateSetup.exe
```

安裝到 `C:\Program Files\Ferrate`，開始功能表有「Ferrate」。**MSI 不會把 Ferrate 註冊成可選的預設
瀏覽器**（沒有寫 `RegisteredApplications` / `URLAssociations`），見已知缺口。安裝檔沒有簽章，
SmartScreen 會警告。

### 檔案位置

| 內容 | 位置 |
|---|---|
| Profile | `%APPDATA%\Ferrate`（Roaming） |
| HTTP 磁碟快取 | `%LOCALAPPDATA%\Ferrate\cache.sqlite3`（和 Firefox 一樣不放在 Roaming） |
| 下載 | 使用者的「下載」資料夾 |
| 記錄 | stderr；GUI 程式沒有主控台，請從 PowerShell 啟動並重新導向：`.\target\release\servoshell.exe 2> ferrate.log`，加 `$env:RUST_LOG="info"` |

## 3. 單元測試

```sh
./mach test-unit --release -p servoshell      # Windows: .\mach test-unit --release -p servoshell
./mach test-unit --release -p servo-fonts -p servo-net
```

`test-unit` 用 cargo-nextest（Linux 的 bootstrap 會裝；Windows 用 `cargo install cargo-nextest --locked`）。

## 4. bench/ 的端對端測試（外層 repo `browser/bench`，WebDriver）

需要 Python 3 與 `psutil`（`pip install psutil`）。每個測試自己啟動瀏覽器、用拋棄式 profile、結束時
關掉自己啟動的程序。`FERRATE_SHELL` 指向執行檔，`FERRATE_PORT_OFFSET` 避免和其他執行中的瀏覽器
搶埠號：

```sh
cd browser/bench
FERRATE_SHELL=$PWD/../servo/target/release/servoshell FERRATE_PORT_OFFSET=780 python3 test_find.py
```
```powershell
$env:FERRATE_SHELL="$PWD\..\servo\target\release\servoshell.exe"; $env:FERRATE_PORT_OFFSET=780
python test_find.py
```

**預期在 Linux/Windows 上能跑的**（不依賴 macOS API）：`test_click_after_load`、`test_find`、
`test_m4_content`、`test_extensions`、`test_privacy_m4`、`test_settings`、`test_private_window`、
`test_history`、`test_content_blocking`、`test_background_images`、`test_background_video`、
`test_freeze`、`test_image_error_loop`、`test_media_autoplay`、`test_mse_live`、`test_timer_budget`、
`test_youtube_live`。

**目前只能在 macOS 上跑的**：
- 匯入 `bench.py` 的測試在匯入時就會失敗，因為 `bench.py` 在模組層級載入 `/usr/lib/libproc.dylib`
  （`proc_pid_rusage` / `phys_footprint` / thread 名稱）：`test_downloads`、`test_session_restore`、
  `test_youtube`、`test_youtube_shorts`、`test_mse`、`test_multiprocess`、`test_event_loop_sharing`、
  `test_image_discard`、`test_media_release`、`test_occlusion`、`test_occlusion_youtube`、
  `test_shrink_gc`、`test_tab_unload`、`test_timer_alignment`、`test_webaudio_autoplay`。
  要在 Linux 上跑，得先把 `bench.py` 的 libproc 部分改成延遲載入，並用 `/proc/<pid>/status` 的
  `RssAnon`（Ferrate 的 `memory.rs` 在 Linux 上就是用這個）代替 `phys_footprint`。
- 用 `osascript` 送真實按鍵：`test_menubar`、`test_tab_shortcuts`（Linux 可以改用 `xdotool`，
  Windows 用 `SendInput`）。
- 用 `.app` 與 `ditto`：`test_update`（更新器在 Linux/Windows 上本來就關閉）。
- `bench.py`、`tabs.py`、`power.py`、`compat.py`、`browserbench.py`、`ci.py`：比較用的瀏覽器路徑寫死
  在 `/Applications`，記憶體用 `phys_footprint`，`power.py` 用 `powermetrics`。

## 5. 手動測試清單（依風險排序，越前面越可能出問題）

1. **啟動**：第一次啟動不當掉；視窗出現、首頁（`servo:newtab`）載入；關閉後 `session.json`
   寫入 profile 目錄，下次啟動恢復分頁。Linux 分別在 **Wayland 與 X11**（`WAYLAND_DISPLAY=`）下試。
   Windows 試一次「直接雙擊安裝後的捷徑」（不經 PowerShell，確認 GStreamer DLL 找得到）。
2. **GPU / 繪製**：捲動長頁面、縮放視窗、最大化、全螢幕（F11）時沒有黑畫面或閃爍。Linux 用 NVIDIA
   專有驅動時特別注意（EGL）。Windows 走 ANGLE（D3D11）。
3. **影片**：YouTube 1080p 播放、暫停、拖動、切換畫質、全螢幕、Shorts、直播。確認是否用到硬體解碼：
   Linux `GST_DEBUG=2,decodebin*:4 ./target/release/servoshell ... 2>&1 | grep -E 'va|dav1d|avdec'`
   （VA-API 解碼器若沒被選用，試 `GST_PLUGIN_FEATURE_RANK=vah264dec:MAX,vavp9dec:MAX,vaav1dec:MAX`）。
   Windows 目前打包的外掛清單沒有 `d3d11`，只有軟體解碼（libav、vpx），4K/60 可能吃力；AV1 若黑畫面
   代表選到了無法用的解碼器，回報 `GST_DEBUG=3` 記錄。
4. **快捷鍵**（Firefox 的平台慣例）：Ctrl+T/W/N/Shift+P/L/F/G/D/R/Shift+T、Ctrl+Tab、Ctrl+PgUp/PgDn、
   Alt+←/→、F5、F11、Ctrl+±/0、下載面板 **Ctrl+Shift+Y**。分頁 1–8/最後：**Linux 是 Alt+1..9**，Windows
   是 Ctrl+1..9。結束：**Linux Ctrl+Q；Windows 是 Ctrl+Shift+Q**（Ctrl+Q 不做事）。Redo：Windows Ctrl+Y，
   Linux Ctrl+Shift+Z。在網址列打字時這些快捷鍵仍要有效；網頁中的 Ctrl+C/V/X/A/Z 要正常。
5. **選單列**：按一下 Alt（放開）顯示 File/Edit/View/History/Bookmarks/Tools/Help 列，再按一次或點別處
   隱藏；按住 Alt 時顯示；每個選單項目點了都有作用。這條路徑之前只做過型別檢查。
6. **輸入法 (IME)**：注音、倉頡、拼音（Linux：fcitx5 與 ibus 各一次；Windows：微軟注音）。在網址列與
   網頁的 `<input>`、`<textarea>`、contenteditable 裡打中文：候選窗位置、選字、Enter 送出、Backspace。
   切換中文輸入法時 Ctrl+T 等快捷鍵仍有效。
7. **中日韓字型**：沒有指定字型的中文頁面（例如 `data:text/html,<p>繁體中文測試 這個 說 門</p>`）。
   繁體中文系統（Linux `LANG=zh_TW.UTF-8`、Windows 顯示語言「中文(台灣)」）應該用 Noto Sans CJK TC /
   微軟正黑體，簡體用 SC / 微軟雅黑；日文頁面（`lang=ja`）用日文字形。檢查 `navigator.language` 是
   `zh-TW`、`Accept-Language` 標頭是 `zh-TW`。Linux 要裝 `fonts-noto-cjk`。
8. **HiDPI / 分數縮放**：Windows 125%/150%/175%；GNOME 分數縮放（Wayland）、KDE 1.5x。文字清晰、
   egui 工具列大小正確、把視窗拖到不同縮放的螢幕時重新縮放。
9. **捲動手感**：觸控板與滑鼠滾輪的平滑度、慣性。Linux/Windows 沒有 macOS 的 display-link 節拍，仍用
   上游的 120 Hz 計時器與阻塞式 swap；在 60 Hz 螢幕上可能有撕裂或不均勻，請記錄。
10. **下載**：下載檔案到預設資料夾；下載面板的「開啟」用預設程式開啟（Linux `xdg-open`、Windows
    Explorer）；「顯示於資料夾」會開檔案總管並選取檔案。檔名有空白、中文時也要正確。
11. **私密視窗**：Ctrl+Shift+P；關閉後 profile 目錄裡沒有私密瀏覽的歷史、Cookie、下載紀錄。
12. **擴充功能**：`servo:addons` 安裝 .xpi / .crx / 解壓縮資料夾（例如 uBlock Origin Lite）；工具列按鈕、
    彈出視窗、內容腳本。擴充通知在 Linux/Windows 只寫進記錄（沒有系統通知）。
13. **設定頁 `servo:preferences`**：改設定、重開後保留。網站隔離選「shared」或「strict」時，Linux x86_64
    會用 gaol 沙箱；Windows 與 aarch64 Linux 只做程序分離、**沒有沙箱**（不會再當掉，但也沒有保護）。
14. **匯入瀏覽器資料**：從 Firefox（Linux 含 snap 與 flatpak 的 profile；Windows `%APPDATA%\Mozilla`）、
    Chrome / Chromium / Edge 匯入書籤與歷史。
15. **第二個實例**：瀏覽器開著時再啟動一次（或從其他程式點連結）會開出**第二個獨立程序、共用同一個
    profile**，不會把網址交給已開的視窗。請確認不會毀損資料；這是已知缺口。
16. **更新器**：Linux/Windows 上停用（只在 `.app` 內執行時啟用），記錄裡會看到
    `Not running from an app bundle; updates are off`（需設定 `shell_update_url` 才會檢查）。
17. **記憶體 / 分頁卸載**：開 20 個分頁，`servo:memory`（Tools → Memory Use）有數字。footprint 在
    Linux 是 `RssAnon`，Windows 是 private bytes（工作管理員「詳細資料」的「記憶體」）；預設預算是實體
    記憶體的 1/10，超過時最久沒看的背景分頁會被卸載，切回去會重新載入。

## 6. 已知缺口（依各平台使用者遇到的可能性排序）

### Linux
1. 第二次啟動不會轉交給執行中的實例（沒有 remoting / D-Bus），兩個程序共用 profile。
2. 沒有 display-link 節拍與非阻塞 present（ADR-0025 第 4 項、ADR-0044）：用 120 Hz 計時器，捲動與動畫
   可能比 macOS 不平順。
3. 硬體解碼取決於發行版的 GStreamer 與 VA-API 驅動與 rank；未驗證。AV1 是否宣告支援取決於已安裝的
   解碼器，若只有不可用的 AV1 解碼器，YouTube 可能黑畫面。
4. 視窗遮蔽（ADR-0031）靠 winit 的 `Occluded` 事件；在 X11/Wayland 上 winit 可能不送，遮蔽時不會降頻
   （安全的退化：只是比較耗電）。
5. 擴充通知只記錄、沒有桌面通知；沒有 native messaging。
6. aarch64 Linux 沒有內容程序沙箱。
7. 沒有 .deb/.rpm/AppImage/Flatpak；tarball 依賴系統 GStreamer。
8. 標籤列不在標題列裡：Linux/Windows 使用系統標題列（`-b/--no-native-titlebar` 可關掉，但沒有自己的
   最小化/關閉按鈕）。

### Windows
1. 打包的 GStreamer 外掛沒有 `gstd3d11`（硬體解碼）與 `gstdav1d`；只有軟體解碼。要試硬體解碼：在
   `components/servo/gstreamer_plugin_lists/windows.rs.in` 加 `"gstd3d11"`，並把它依賴的
   `gstd3d11-1.0-0.dll`、`gstcodecs-1.0-0.dll`、`gstdxva-1.0-0.dll` 加進 `python/servo/gstreamer.py`
   的 `GSTREAMER_WIN_DEPENDENCY_LIBS`，再用 `dumpbin /dependents gstd3d11.dll` 確認沒有漏掉的 DLL。
2. 第二次啟動不會轉交給執行中的實例。
3. 沒有預設瀏覽器註冊（MSI 沒寫 `Capabilities` / `URLAssociations`），也不能從「預設應用程式」選 Ferrate。
4. 沒有內容程序沙箱；開網站隔離時內容程序不受限制。內容程序也不會隨主程序死亡而結束（沒有 Job Object），
   主程序當掉時可能留下孤兒程序。
5. 下載的檔案沒有 Mark-of-the-Web（`Zone.Identifier`），SmartScreen 不會檢查下載的執行檔。
6. 刷新節拍同 Linux 第 2 點；HiDPI 與分數縮放未驗證。
7. 安裝檔與執行檔沒有簽章；沒有自動更新。
8. 介面（egui 工具列、分頁標題）的中文字型固定用微軟雅黑（簡體字形）；網頁內容才會依地區選正黑體。
9. 擴充通知只記錄；主控台 Ctrl+C 不會先存工作階段（沒有 `SetConsoleCtrlHandler`）。

### 兩者共同
- 內部網址 scheme 仍是 `servo:`（例如 `servo:newtab`、`servo:preferences`），沒有改名。
- `.github/workflows/` 的上游工作流程假設 Servo 的 CI 基礎設施；要在 GitHub 上建置這個 fork，用
  `.github/workflows/ferrate-desktop.yml`（只能手動觸發）。fork 單獨推上 GitHub 時沒有
  `../third_party/surfman`，該工作流程會從 crates.io 補上；本機建置請照第 0 節做。

## 7. 在 macOS 上做過的交叉型別檢查（重現方式）

只證明 Rust 程式碼能對該目標通過型別檢查，**不代表能連結或執行**。C/C++ 相依套件用 zig（Linux）與
cargo-xwin 的 Windows SDK 標頭（Windows）編譯，部分 build script 以替身繞過。

- Linux：`cargo check --release --target x86_64-unknown-linux-gnu -p servoshell`，zig 0.13 當 C/C++
  編譯器、`libudev.pc` 替身、`freetype` 用 `--config 'target.x86_64-unknown-linux-gnu.freetype.rustc-link-lib=["freetype"]'`
  略過 bundled 建置、bindgen 用 zig 的 glibc/libc++ 標頭。
- Windows：`cargo check --release --target x86_64-pc-windows-msvc -p servoshell`，`cargo xwin env` 提供
  MSVC CRT 與 Windows SDK、Xcode 的 clang 以 `--driver-mode=cl` 充當 `clang-cl`、`llvm-lib` 用 rustup 的
  `llvm-ar`。

結果（2026-11-30，branch `agent/sweep`）：兩個目標的 `-p servoshell`（lib、bin 與 `--tests`）連同整個相依
圖都通過，Ferrate 的 crate 沒有任何警告。過程中找到並修好兩個會讓建置失敗的錯誤：Linux 上
`servo-allocator` 找不到 `tikv_jemallocator`（相依被誤移到 macOS 專用區），Windows 上
`servo-constellation` 的 `process_manager.rs` 呼叫 `libc::waitpid/kill`。Windows 檢查時暫時拿掉了
`ports/servoshell/build.rs` 的「不支援交叉編譯到 Windows」panic（沒有提交）；在 Windows 上原生建置時
它會照常用 winresource 嵌入圖示與 manifest。

腳本與詳細紀錄在當次工作階段的暫存目錄，沒有放進 repo；在真正的 Linux/Windows 上直接 `./mach build`
即可，不需要這些。
