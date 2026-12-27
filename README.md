<p align="center">
  <img src="ui/public/grovecall.png" width="88" height="88" alt="湖蓝色的友声图标，一只白色小鸟正仰头鸣叫">
</p>

<h1 align="center">友声 GroveCall</h1>

<p align="center">
  Windows 游戏组队语音。用自己的电脑开房，发个链接，和队友一起通话、发消息。
</p>

<p align="center">
  <strong><a href="https://github.com/duankong/yousheng/releases/latest/download/yousheng-windows-x64-setup.exe">下载 Windows x64 安装包</a></strong>
  &nbsp; · &nbsp; <a href="https://github.com/duankong/yousheng/releases/latest">更新说明与源码</a>
</p>

![三人正在友声房间里聊天，右侧展开了阿白的个人收听设置，音量为 80%](docs/images/room.webp)

## 和队友开一局

房主和队友安装同一个客户端，第一次打开时填个昵称就行。无需注册账号或另租服务器。

1. **开房**　友声自动在本机开启房间。在首页点「邀请好友 → 复制链接」，发给队友。
2. **加入**　队友打开链接，或在首页点「加入房间」粘贴链接。下次可以从「历史房间」直接加入。
3. **通话**　看到底部的「语音已连接」就能开麦。集合点、游戏房间号也可以发在聊天里。

<p align="center">
  <a href="docs/images/home.webp"><img src="docs/images/home.webp" width="49%" alt="我的房间首页，可邀请好友、加入房间或从历史房间重进"></a>
  <a href="docs/images/audio.webp"><img src="docs/images/audio.webp" width="49%" alt="声音设置，可选择输入输出设备、发言方式和语音激活阈值"></a>
</p>

## 游戏里怎么调声音

- **快捷调音**　点右下角的麦克风或扬声器切换静音。鼠标悬停后拖动滑块，调完扬声器音量会播放试听音。
- **队友音量**　点成员列表里的队友，单独调节音量或开启「我不听此人」。只有你听到的声音会变。
- **发言方式**　在「软件设置 → 声音」选择持续开麦、语音激活或按键说话。语音激活可对照实时输入电平调阈值，按键说话可设全局快捷键。
- **耳机和麦克风**　在同一页切换输入、输出设备，按需开启降噪和回声消除。设置即时生效，保存在本机。

## 房间与连接

**房主要保持在线。** 访客可以随时退出。房主关闭房间、退出友声或成功加入另一个房间后，原房间的通话就会结束。房间保留本次会话最近 100 条消息，关房后清空。

点聊天框左侧的图片或回形针按钮选文件，也可以直接粘贴截图。按 Enter 发送附件，输入框里的文字会保留。点击图片可放大，点击下载图标可保存到系统的「下载」文件夹。

单个附件最大 16 MiB。房主在内存中暂存最近 64 MiB 的附件，新加入的队友也能下载。超出容量时，最早的附件会在聊天记录中标为「附件已过期」。

滚动到图片附近时，聊天窗口会自动预览 2 MiB 以内的图片。更大的图片需要点击「查看图片」。客户端为当前房间缓存最多 8 MiB 的预览原图，保存时可以复用缓存。

<details>
<summary><strong>怎么换头像、发多行消息或找回未确认的消息？</strong></summary>

点自己的头像可以修改昵称、换头像或恢复默认头像。聊天时按 <kbd>Enter</kbd> 发送，按 <kbd>Shift</kbd> + <kbd>Enter</kbd> 换行。

等房主确认时可以继续发下一条。遇到「发送未确认」，先核对聊天记录，再决定是否点「放回输入框」重发。

</details>

<details>
<summary><strong>听到断音或延迟，怎么查连接？</strong></summary>

友声优先尝试直连，需要时通过 iroh 中继。点窗口底部的连接状态，访客能看到连接方式以及到房主的网络往返时间。房主能分别查看直连和中继的连接数、往返时间与发送速率。双方都能查看最近一条文字消息的确认耗时。

需要进一步排查时，在退出友声前打开「软件设置 → 通话诊断 → 导出诊断」。报告保存在「下载」文件夹，记录本次运行最近 30 分钟的设备、语音和网络统计。

</details>

<details>
<summary><strong>怎么更新客户端？</strong></summary>

在「软件设置 → 软件更新」手动检查新版本，也可以关闭启动时自动检查。结束通话回到首页后，点「下载并安装」。友声会验证更新，关闭本机空房间并重新启动。

</details>

## 开发与构建

桌面端使用 Tauri、Vue 和 Rust。[界面组件](ui/src/features) 处理房间和声音交互，[lobby](src-tauri/src/lobby) 管理成员与语音资格，[chat](src-tauri/src/chat) 管理当局消息。房主运行随包的 LiveKit Server，[network](src-tauri/src/network.rs) 通过 iroh 传递信令和媒体包，[voice](src-tauri/src/voice) 负责音频采集、处理和播放。

<details>
<summary><strong>在 Windows 上运行、测试和打包</strong></summary>

准备 Windows x64、Node.js 22.12 或更高版本、Rust stable MSVC、带 Windows SDK 的 Visual Studio C++ Build Tools 和 WebView2。打开 PowerShell，在仓库根目录按需运行以下命令。

```powershell
.\scripts\desktop.ps1 dev
.\scripts\desktop.ps1 test
.\scripts\desktop.ps1 test -Integration
.\scripts\desktop.ps1 build
```

脚本会下载锁定版本的依赖，并校验官方 LiveKit Server 和 WebRTC 压缩包。`test -Integration` 还会启动语音服务和独立客户端，验证本机中继场景。做桌面冒烟测试时，可将 `DUIPIN_DATA_DIR` 指向临时目录，隔离测试身份、设置和历史房间。

本地安装包位于 `src-tauri/target/x86_64-pc-windows-msvc/release/bundle/nsis/`。

</details>

<details>
<summary><strong>为自己的分发版本配置 HTTPS 邀请</strong></summary>

默认邀请使用 `duipin://`。如果聊天工具限制自定义协议，可以把链接粘贴到客户端。要使用 HTTPS 邀请，将 [邀请页](invite/index.html) 托管在自己的 HTTPS 地址，构建前将环境变量 `DUIPIN_INVITE_BASE` 设为该地址。邀请凭证放在链接片段中。

</details>

<details>
<summary><strong>签名与 GitHub Releases</strong></summary>

正式发布前，用干净的发布提交重新构建并测试，以带注释的 `v<版本号>` 标签标记该提交。将 `TAURI_SIGNING_PRIVATE_KEY` 指向与项目更新公钥配对的私钥文件。若密钥设有密码，将密码放入 `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`。妥善保管密钥和密码，后续更新需要使用同一把密钥签名。[Tauri 更新签名文档](https://v2.tauri.app/plugin/updater/)

在仓库根目录运行以下命令。将 `-Notes` 换成本次更新说明，并为 `-OutputDirectory` 指定一个新目录。

```powershell
.\scripts\desktop.ps1 build -SignedRelease
$version = (Get-Content src-tauri/tauri.conf.json -Raw -Encoding UTF8 | ConvertFrom-Json).version
$installer = "src-tauri/target/x86_64-pc-windows-msvc/release/bundle/nsis/友声_${version}_x64-setup.exe"
.\scripts\release-assets.ps1 -Revision "v$version" -Installer $installer -OutputDirectory (Join-Path $env:TEMP "yousheng-$version") -Notes '本次版本的更新说明'
```

打包脚本读取安装包旁的 `.exe.sig` 并生成以下四个文件。将它们上传到对应标签的 GitHub Release，标为 Latest 后，客户端即可通过 `latest.json` 发现新版本。

| 文件 | 用途 |
| --- | --- |
| `yousheng-windows-x64-setup.exe` | 玩家直接安装、客户端更新和签名校验 |
| `yousheng-<版本号>-windows-x64.zip` | 同一安装包的压缩版 |
| `yousheng-<版本号>-source.zip` | 发布提交的源码、依赖锁文件和构建脚本 |
| `latest.json` | 更新版本、说明、签名和该版本的安装包地址 |

</details>

---

<p align="center">嘤其鸣矣，求其友声。<br><sub>「友声」与图标中的鸣鸟取意于<a href="https://ctext.org/book-of-poetry/fa-mu/zhs">《诗经·小雅·伐木》</a></sub></p>
