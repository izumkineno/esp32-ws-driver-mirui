# SD 卡后端切换报告：embedded-sdmmc SPI 驱动（2026-12-24）

结论：主树 SD 后端已从手写 DW_MMC 寄存器驱动切换为
`embedded-sdmmc` 0.10 的 `SdCard` SPI 驱动（只换块设备层，
上层手写 `sd_fs` FAT32/exFAT 读取器不变）。依据：官方 Rust
生态无同类 wedge/CMD8 报告（esp-hal SDMMC 驱动 2026-07-09
PR#5760 才合并、S3 无 HIL、sdmmc 标签仅 3 条 open issue），
而同一 wedge 物理在官方 IDF C 生态有明文记录
（esp-idf#11438 open、sdspi example README、#14000 维护者
建议给卡加 MOSFET 断电）。DW_MMC 手写驱动的踩坑史见
`docs/sd-dwmmc-pitfalls.md`。

## 架构

| 层 | 实现 | 位置 |
|---|---|---|
| SPI 总线 | SPI3，CLK=GPIO14，DI=GPIO17，DO=GPIO16，Mode0 | `src/esp/board.rs` init |
| 片选 CS | TCA9554 EXIO SD_D3，初始化时拉低后常低 | `src/esp/board.rs` init |
| SpiDevice 适配 | `SdSpiDevice`（esp-hal Spi → embedded-hal SpiDevice） | `src/drivers/sd_card.rs` |
| 卡协议/初始化 | `embedded_sdmmc::SdCard`（crate） | `src/drivers/sd_card.rs` |
| 块设备接口 | `SdProbe::{probe, read_sector}` 实现 `sd_fs::BlockDev` | `src/drivers/sd_card.rs` |
| FAT 文件系统 | 手写 `sd_fs`（FAT32+exFAT，挂载/目录/文件游标） | `src/drivers/sd_fs.rs`（未动） |

未使用 crate 的 `VolumeManager` 文件系统层：它只支持
FAT12/16/32、无 exFAT，且浏览器/MP3 已围绕 `sd_fs` 游标 API
成型。换驱动层保留 exFAT 与全部上层逻辑。

## 三个关键决策（均有上板证据）

1. **CS 常低**：运行时 I2C0 被触摸驱动占用，CS 只能在
   board init 阶段（I2C 还在本地时）操作一次。协议上可行，
   因为 crate 每条命令前 `wait_not_busy` 轮询 0xFF 空闲
   字节，字节流 framing 不依赖 CS 边沿。74+ 时钟前导在
   CS 高电平时于 init 内发完（400kHz ×16 字节）。
2. **CRC 关闭**（`AcquireOpts.use_crc=false`）：默认开 CRC
   时 CMD59 使能被拒（`CantEnableCRC`，卡有响应但 R1 不对），
   关后通过。代价：块读不验 CRC。2026-12-24 全部测试读
   （目录/文件/MP3 流）零错误。
3. **变速纪律**：acquire 固定 400kHz（SD 规范初始化时钟），
   成功后升 10MHz；每次 re-probe 先降回 400kHz 再
   `mark_card_uninit` 重 acquire。10MHz 下重 acquire 会让
   POR 新卡永远 `CardNotFound`（热插恢复不了），这是修复前
   「进 SD 页卡死」的根因——页面进入触发同步探测，10MHz
   下反复失败堵住主循环。

## CMD58 插曲与定性

首次 SPI 实验时 probe 持续 `Cmd58Error`。裸 SPI 诊断
（绕过 crate 手发 CMD0/8/55/ACMD41/58）结果：
`CMD0 r1=01`（卡立即响应，SD 楔死态被 SPI 入口重置）、
`CMD8 r1=09`（非法，卡刚入口未落稳）、`CMD58 r1=05`（非法）；
同一轮诊断之后 crate acquire 一次通过
（`card detected: 30436 MiB free Some(30419)`）。
定性（推断）：CMD58 失败是卡首次进入 SPI 模式时内部
初始化未落稳的症状，诊断序列的 100 轮 ACMD41 替它走完
初始化后即恢复；卡真断电（POR）后冷入口在卡2 上一次成功，
证明非库兼容问题。诊断代码未进主树。

## 验证矩阵（2026-12-24，COM3 串口实测）

| 卡 | 开机识别 | 冷入口 acquire | 热拔插 | 备注 |
|---|---|---|---|---|
| 卡1 30GiB FAT32 | ✓ `30436 MiB free 30419` | ✓ | ✓ `card lost→detected` 多周期 | MP3 流播放 ✓（87 帧 avok，0 err） |
| 卡2 500G | ✓ `488960 MiB free 300547` | ✓ 一次成功 | 未单测（同机制） | — |

观察：SPI 路径下十几次启动/烧录/热拔插零楔死；DW_MMC
路径同期多次楔死。注意 SPI 同样有理论楔死风险
（esp-idf#14000 即 SPI 模式楔死），当前证据是「恢复窗口
大得多」（crate 的 SdFat 式 flush+CMD0 重试 acquire），
不是「不可能楔死」。

## 已知限制

- CRC 关：读数据静默损坏风险（crate 文档亦警示）；本次
  测试零错误，后续若换卡出现怪异读数先查 CRC。
- 速度：10MHz SPI ≈ 1.25MB/s，约为 DW 20MHz 1-bit 的一半；
  浏览/MP3（128kbps）场景无感，大文件拷贝场景会慢。
- 样本量：2 张卡；混品牌老卡（SD1）未测。
- CS 常低意味着插卡瞬间卡即被选中；靠 SPI Mode0 空闲
  时钟为低 + acquire 的 0xFF flush 帧定界，目前热插可靠。

## 回滚

DW_MMC 驱动在 git 历史中（本文件落盘时的主树未提交
状态以 working tree 为准）。回滚需恢复
`src/drivers/sd_card.rs`、`src/esp/board.rs`、
`src/main.rs`、`Cargo.toml` 四文件并重建
（`cargo +esp100 build --release`，见实验副本技能注记）。
实验副本保留在 ovnfs checkout `sd-embedded-exp`（含诊断
代码与完整构建缓存），删：`ovnfs rm sd-embedded-exp`。
