# AFC Finder Turbo v0.1.5

面向 Windows x64 的 Rust / egui AFC 文件管理器。用 USB 连接设备，解锁并信任这台电脑，然后运行 EXE。Windows 需要 Apple Devices 或 iTunes 提供的 Apple Mobile Device 服务。默认选择 4 个传输连接、1 MiB 应用层块和独立上传目录。

## 使用

- 选择设备和服务。普通 AFC 浏览媒体目录；应用文件共享通过 House Arrest 打开 Documents，也保留了上游的应用容器、崩溃报告浏览、目录创建与删除入口。应用权限由系统决定。
- 用 **Upload Files** 多选本地文件，或用 **Upload Folder** 递归上传。下载时可选择单个条目的保存位置，或勾选多个条目后用 **Download checked** 选择目标目录。
- **Exchange files** 在一个任务里同时上传本地文件并下载已勾选的设备条目。上下行共享连接预算。单击普通上传和下载按钮分别提交的任务按顺序执行。
- 可选 1、2、4、8、16 个传输连接，独立于浏览连接。块大小为 64 KiB、256 KiB、1 MiB 和 4 MiB。每个连接独占一个 AFC 会话，同一任务内重复使用。大文件以 16 MiB 为一个可恢复的区段，多个 Tokio 工作任务各自打开设备文件，使用 AFC Seek 和独立本地文件句柄写入指定偏移。
- 状态栏每约半秒采样一次新增有效载荷，显示实时、平均、峰值和剩余载荷 ETA。扫描、建连、校验、发布计入最终平均用时。复用字节单列。ETA 只估计剩余载荷，校验和发布阶段会单独显示。速率使用十进制 MB/s。

选择 4 MiB 时，每个应用块按最多 1 MiB 的片段从磁盘送入 AFC，下载和校验也逐片消费。这样 16 个上传连接的应用读缓冲合计最多 16 MiB，协议库和界面还会占用额外内存。后台传输任务发生 Rust panic 时会向界面返回错误，并尝试在 Windows 临时目录写入最近一次 panic 的记录：%TEMP%\AFC-Finder-Turbo-last-panic.txt。系统强制结束进程时可能不会生成此文件。

界面内置 Noto Sans CJK SC 字体，普通文本和等宽日志均可显示简繁中文。字体许可证可在 Logs 中展开查看，源码内附 assets/fonts/OFL.txt。

传输状态下方另有 SHA-256 校验进度条，显示当前文件名、校验阶段、已读取大小、阶段总量和百分比。设备回读、本地摘要、续传前缀或分段回读分别计量；多文件同时校验时优先显示最早开始的活动项，并标出其他活动项数量。

## 发布和恢复

下载先写到同目录的随机名 `.part`。每段写入后刷盘，将源数据的 SHA-256 与本地回读结果比较，再生成检查点。重试会校验已完成的段；只要复用了旧段，发布前就额外比对本地整文件和设备整文件 SHA-256。最后检查源文件类型、大小和修改时间。Windows 使用禁止替换目标的同目录移动。已有目标只有在内容相同时才算完成。

上传先计算本地 SHA-256。单文件超过 16 MiB 且分到至少两个连接时，每条连接以非截断读写模式打开同一设备暂存文件，按 16 MiB 区段分别定位并写入。状态栏的 upload writers 显示当前及峰值在途写入连接数。续传按已确认的区段补写空缺，允许更换连接数或块大小。顺序上传及旧版暂存文件继续使用前缀 SHA-256 验证后追加。发布前从设备回读整个暂存文件，和原始摘要比对。整个目录按文件逐一发布，中途出错时已完成的文件仍可使用。

在 **Upload to** 选择 **Current folder**，然后点 **Upload Files...**，会将文件以原名放入正在浏览的设备目录。例如浏览 /Documents 时上传 demo.pdf，完成后路径就是 /Documents/demo.pdf。**New private folder** 是默认的独立目录模式。使用 **Upload Folder...** 会保留所选源文件夹本身和子目录结构。

直接发布优先使用设备的硬链接操作。设备拒绝硬链接时，在同一台电脑的 Turbo 实例间锁定目标路径，并在重命名前再次检查目标不存在。已有同名文件只有在 SHA-256 相同时算作已完成，内容不同时停止。AFC 的检查与重命名是两个请求；使用当前目录模式时，应避免其他设备应用或另一台电脑同时创建同名文件。

发生断线后，重新连接同一设备，选同一服务、源文件和目标目录，再次提交。独立上传目录按所选本地路径集合识别，重试时应选择同一组源。恢复状态保存在 Windows 临时目录下的 `afc-finder-turbo-v01`。丢失恢复状态后，旧暂存文件会被保留。损坏的已完成段或不匹配的上传前缀会使任务停止，可选择新的目标重新传输。避免在传输中编辑源文件。递归复制会拒绝符号链接、Windows 重解析点和无法安全映射到本地的名称。

## 构建与验证

需要当前稳定版 Rust MSVC x64 工具链、Visual Studio C++ Build Tools、Windows SDK 和 CMake。本次使用 rustc 1.100.1。GitHub Actions 在 push、pull_request 和手动触发时测试、编译并上传 Windows x64 EXE、许可证和 SHA-256。工作流只需读取仓库权限。

```powershell
cargo test --release --locked --target x86_64-pc-windows-msvc
cargo build --release --locked --target x86_64-pc-windows-msvc
```

两个可选的真机测试需要恰好一台已信任的 USB 设备。往返测试要求设备至少有 1 GiB 可用空间，生成 256 MiB 测试文件，在随机命名的测试目录完成上传、五组下载、递归目录和同时上下行，并清理本次创建的设备目录。共享测试只读取一个支持文件共享的应用的 Documents 目录列表。

```powershell
cargo test --release --locked trusted_usb_roundtrip -- --ignored --nocapture
cargo test --release --locked trusted_usb_house_arrest -- --ignored --nocapture
```

实测速率与验证范围见 [验证记录](VALIDATION.md)。

## 源码依据与许可

- GUI 与服务选择基于 Jackson Coxson 的 AFC Finder，提交 `f0b3217d78e7f15fb9d592bfd4e0e76b0b14a623`。原项目 README 声明 MIT，源码保留作者署名。[上游源码](https://github.com/jkcoxson/afc_finder/tree/f0b3217d78e7f15fb9d592bfd4e0e76b0b14a623)
- 参考 Alex Beesley 在 `src/main/device/session.ts` 中以独立 AFC 会话分摊任务、复用连接的实现。Turbo 的传输引擎用 Rust 实现。[参考源码](https://github.com/AlexBeesley/ios_transfer/blob/fa74920d84be79faee6c56decabcb1a869fa13f4/src/main/device/session.ts)
- 实际锁定并编译的库为 `idevice 0.1.68`。其文件描述符提供 `AsyncSeek`、`read_n`、`write_entire` 和显式 `close`。内部 `MAX_TRANSFER` 为 1 MiB，因此选择 4 MiB 会在协议层拆包。[idevice 0.1.68 源码](https://docs.rs/crate/idevice/0.1.68/source/src/services/afc/inner_file.rs)

MIT 文本和署名见 [LICENSE](LICENSE) 与 [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt)。
