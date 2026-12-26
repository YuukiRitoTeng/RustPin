<div align="center">

<img src="assets/icon.png" alt="RustPin Logo" width="96" />

# RustPin

**轻量、顺手的 Windows 截图与屏幕工作流工具：截图、标注、贴图、OCR、长截图与录屏，一套工具完成。**

*Lightweight Windows screenshot & screen workflow tool: capture, annotate, pin, OCR, scrolling capture and recording.*

<br>

[![Release](https://img.shields.io/github/v/release/YuukiRitoTeng/RustPin?style=for-the-badge&color=2589ff)](https://github.com/YuukiRitoTeng/RustPin/releases/latest)
[![License](https://img.shields.io/badge/License-MIT-2ea043?style=for-the-badge)](https://opensource.org/licenses/MIT)
[![Last commit](https://img.shields.io/github/last-commit/YuukiRitoTeng/RustPin/dev?style=for-the-badge&color=17a854)](https://github.com/YuukiRitoTeng/RustPin/commits/dev)
<br>
![Windows 10 / 11](https://img.shields.io/badge/Windows_10%20%2F%2011_x64-0078D4?style=for-the-badge&logo=windows&logoColor=white)
![Rust](https://img.shields.io/badge/Rust-000000?style=for-the-badge&logo=rust&logoColor=white)
![Pure Win32](https://img.shields.io/badge/纯_Win32-0d6e84?style=for-the-badge)

[💎 亮点](#-亮点) · [✨ 功能](#-功能) · [🚀 使用](#-使用) · [⌨️ 快捷键](#-快捷键) · [❓ 常见问题](#-常见问题) · [🔨 构建](#-构建)

</div>

---

<div align="center">

<img src="docs/media/demo.gif" alt="RustPin 截图、标注与贴图演示" width="900" />

<sub>截图、标注、贴图、OCR、长截图与录屏，一套工具完成。</sub>

</div>

## 💎 亮点

| | |
| :---: | --- |
| 🪶 **轻巧便携** | Rust + 纯 Win32 单文件绿色版，体积不到 2 MB（约 1.86 MB），解压即运行，无需安装 |
| ⌨️ **接管 Win+Shift+S** | 本定制版默认接管系统截图键，按下即进入 RustPin 截图，其他全局快捷键默认不绑定 |
| 🌈 **HDR 色彩修复** | 修复 HDR 下普通截图偶发过曝：首帧等待与重试机制 + FP16 帧色调映射 + 逐屏 SDR 白点还原，实测截图色彩与屏幕一致 |
| 🔄 **每日自动同步原版** | 默认分支 `dev` 每天自动检查原版正式 Release，无冲突且 Windows 检查通过后自动发布本 Fork 新版本 |
| 📌 **截图即贴图** | `F2` 一键把截图固定在桌面最上层，缩放、调透明度、标注、OCR、穿透都不用来回切窗口 |
| 🔍 **本地 OCR + AI** | 默认本地 OCR 识别文字并自动回退 Windows 原生 OCR，也可切换本地或 AI OCR 引擎做翻译 |

## ✨ 功能

- ✂️ **智能截图**：按 `Win+Shift+S` 开始截图，鼠标移动时优先吸附窗口、按钮和网页区域，也可自由框选任意矩形；未框选时滚轮切换父/子 UI 元素，`Tab` 切换「智能元素 / 仅窗口」吸附模式
- 🖌️ **快速标注**：选区下方直接呼出工具栏，支持矩形、折线、箭头、画笔、文字、序号、水印、马赛克等；支持撤销 / 重做、`M` 像素标尺对齐测量、吸管取色与最近取色记录
- 📌 **桌面贴图**：把截图、复制的图片、文字或颜色值固定在桌面最上层；支持滚轮缩放、拖动、`Ctrl+滚轮` 调透明度、复制、保存、旋转、镜像、编辑标注、识别文字、置顶或鼠标穿透，可一键隐藏 / 显示全部贴图
- 🔤 **文字提取与翻译**：`T` 打开文字识别窗口，结果可直接复制；「显示译文 / 译文覆盖」按需显示翻译；默认本地 OCR 并在失败时自动回退 Windows 原生 OCR，也可在 **设置中心 → 文字识别** 配置 AI OCR
- 📜 **长截图**：`L` 打开长截图，支持纵向网页或横向表格拼接、自动滚动，完成后可复制、保存、贴图或继续编辑
- 🎬 **录屏**：`G` 打开录屏工具栏，支持 MP4 / GIF、帧率、倒计时和声音来源选择，可显示鼠标和键盘按键；结束后保存到设定目录，点右下角通知即可定位文件
- 🕘 **截图历史与取色历史**：托盘菜单可打开截图历史和最近取色，历史保留数量可在设置中调整
- ⚙️ **设置中心**：自定义快捷键、保存目录、贴图外观、OCR 引擎与开机自启；支持双击托盘图标唤起原有截图模式

> ⚠️ **已知限制**
> - HDR 修复目前只覆盖普通截图，**长截图和录屏在 HDR 下仍会过曝**，尚未修复。
> - 当焦点停留在**管理员权限窗口**上时，`Win+Shift+S` 会弹出系统自带截图工具（此时 RustPin 未接管成功，属正常现象）。

## 🚀 使用

到 [本 Fork 的 Releases](https://github.com/YuukiRitoTeng/RustPin/releases/latest) 下载 `rustpin.exe`（同页附带 `rustpin.exe.sha256` 校验文件），放到任意文件夹双击即可运行。**请勿用原作者的安装包覆盖定制版**。首次启动后驻留系统托盘：双击托盘图标唤起截图，右键打开截图、历史、设置和退出菜单。

| 操作 | 方法 |
| --- | --- |
| ▶️ 开始截图 | 按 **`Win+Shift+S`**（默认接管系统截图，选复制工具时松手即复制）；或双击托盘图标用原有截图模式 |
| 🖱️ 框选与吸附 | 移动鼠标吸附窗口/控件，`Tab` 切换吸附模式，滚轮切换父子元素，拖动自由框选，`Esc` 或右键取消 |
| ✅ 完成截图 | **`Enter`** 复制，**`F2`** 贴到桌面，**`Ctrl+S`** 另存为 PNG |
| 🖌️ 标注与取色 | 工具栏直接绘制；`Ctrl+Z / Ctrl+Y` 撤销/重做，`M` 标尺，吸管取色后 `C` 复制颜色值 |
| 📌 管理贴图 | 右键贴图可编辑、OCR、旋转、镜像、置顶、穿透；托盘菜单可隐藏/显示全部贴图 |
| 🔤 识别与翻译 | 框选后按 **`T`**，在识别窗口复制原文或点击「显示译文 / 译文覆盖」 |
| 📜 / 🎬 长截图与录屏 | 框选后按 **`L`** 长截图、按 **`G`** 录屏 |
| 🔁 开机自启 | **设置中心 → 系统 →「开机后自动启动 RustPin（当前用户）」**（默认关闭）；若移动了 exe 位置，关掉再打开一次即可更新自启路径 |
| ⏹️ 退出程序 | 右键托盘图标 → **退出**（关闭截图框或贴图只会结束当前操作，不会退出后台） |

文件与配置位置：

- **默认保存目录**：`图片\RustPin`（可在 **设置中心 → 保存** 修改，并开启「截图复制或贴图时自动保存 PNG」）
- **配置目录**：`%APPDATA%\RustPin`（异常日志为其中的 `error.log`）
- **SHA-256 校验**（可选）：`Get-FileHash .\rustpin.exe -Algorithm SHA256`，结果应与 `rustpin.exe.sha256` 一致

### Fork 独立更新

本 Fork 保留 Win+Shift+S 接管、原工具栏样式和 HDR 色彩修复。默认分支 `dev` 每天检查上游正式 Release，在无合并冲突、工作流变更风险且 Windows 检查全部通过时发布 `v<上游版本>+fork.<发布序号>`；否则保持现有 Release。应用内更新仅从本 Fork 获取，不再从上游 GitHub 或 CNB 下载。

首次迁移须手动下载本 Fork 的新版，之后可沿用应用内更新。同步失败时查看 [Actions](https://github.com/YuukiRitoTeng/RustPin/actions/workflows/fork-release.yml)，处理冲突后重新运行，不使用强制同步。

## ⌨️ 快捷键

| 快捷键 | 作用 |
| :--- | :--- |
| `Win+Shift+S` | 默认接管 Windows 系统截图（其他全局快捷键默认未绑定） |
| `Enter` | 复制当前截图 |
| `F2` | 将当前截图贴到桌面 |
| `Ctrl+S` | 保存当前截图为 PNG |
| `T` | 识别并翻译当前选区 |
| `L` | 对当前选区进行长截图 |
| `G` | 对当前选区进行录屏 |
| `Esc` | 取消当前操作或关闭贴图 |

更多截图与贴图操作快捷键：

- **框选时**：`Tab` 切换「智能元素 / 仅窗口」吸附模式；滚轮切换父/子 UI 元素
- **标注时**：`M` 像素标尺；`Shift+2 / 3` 折线 / 箭头；`Shift+8 / -` 文本 / 水印；`C` 复制吸管颜色值；`Ctrl+Z / Ctrl+Y` 撤销 / 重做
- **贴图上**：滚轮缩放，`Ctrl+滚轮` 调透明度，`Ctrl+C` 复制，`Ctrl+S` 保存

全部快捷键可在 **设置中心 → 快捷键** 中查看和重新录制；如组合键被其他软件占用，换一个组合即可。

## ❓ 常见问题

- **需要安装吗？**<br>
  不需要。下载 `rustpin.exe` 后直接双击运行即可，也可以放进 U 盘随身使用。
- **截图保存在哪里？**<br>
  默认保存到 `图片\RustPin`。可在 **设置中心 → 保存** 中修改目录，并开启「截图复制或贴图时自动保存 PNG」。
- **录屏保存在哪里？**<br>
  保存在设置中心配置的保存目录。录屏结束后，点击右下角完成通知即可在资源管理器中定位文件。
- **OCR 没有结果怎么办？**<br>
  打开 **设置中心 → 文字识别**，确认已选择可用的引擎；也可以切换为 Windows 原生 OCR，或填写本地 OCR / AI OCR 所需配置。默认已开启失败回退，通常无需手动处理。
- **快捷键冲突怎么办？**<br>
  打开 **设置中心 → 快捷键**，点击对应的快捷键框重新录制；如果组合键已被其他软件占用，换一个组合即可。
- **为什么有时 Win+Shift+S 打开的是系统截图？**<br>
  如果当前焦点在管理员权限（以管理员身份运行）的窗口上，普通权限运行的 RustPin 无法接管按键，系统截图工具会正常弹出。切回普通窗口再按即可。
- **如何退出 RustPin？**<br>
  右键托盘图标并选择 **退出**。直接关闭截图框或贴图窗口只会结束当前操作，不会退出后台程序。

还有其他问题？欢迎加入 **RustPin 问题反馈群**，交流使用心得、反馈问题或提出建议：

- 微信群：请扫描 [腾讯文档 - RustPin 问题反馈群](https://docs.qq.com/doc/DSmdNaGpNaGxtaHJR) 中的二维码加入。

## 🔨 构建

需要 Windows 10 / 11、Rust 工具链和 Visual Studio「C++ 桌面开发」组件：

```powershell
git clone https://github.com/YuukiRitoTeng/RustPin.git
cd RustPin
cargo run -p rustpin-app
cargo test --workspace
cargo build --release
```

编译产物为 `target\release\rustpin.exe`。更多开发约定请阅读 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 💖 致谢

本项目基于 [just4pepsi/RustPin](https://github.com/just4pepsi/RustPin) 二次开发。截图、标注、贴图、OCR、长截图与录屏等主体功能由原作者及上游贡献者完成，感谢他们开源了优秀的底子；如果觉得这个项目好用，也欢迎去给 [原版仓库](https://github.com/just4pepsi/RustPin) 点个 Star。

本项目链接并认可 [LINUX DO](https://linux.do) 社区。

## 📄 许可证

[MIT License](https://opensource.org/licenses/MIT)（`Cargo.toml` 中声明 `license = "MIT"`，仓库暂未附带独立的 `LICENSE` 文件）。

欢迎提交 Issue 与 Pull Request，参与贡献前请先阅读 [贡献指南（CONTRIBUTING.md）](CONTRIBUTING.md)。

<div align="center">
<br>

**喜欢的话，点个 ⭐ 支持一下吧！**

</div>
