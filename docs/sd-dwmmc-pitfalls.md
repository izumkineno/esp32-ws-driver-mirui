# ESP32-S3 DW_MMC 1-bit SD 卡移植踩坑总结

背景：Waveshare ESP32-S3-Touch-LCD-1.85C，slot1，CLK=GPIO14 / CMD=GPIO17 / D0=GPIO16，
1-bit 模式。目标是把官方 ESP-IDF 示例的 SD 初始化链 1:1 复刻成 Rust
（DW_MMC 外设直控）。最终实现在 `src/drivers/sd_card.rs`，以下每条都是
真机症状 → 根因 → 修法。

调试方法说明：先在独立临时工程跑通最小链路（概率化验证），再移植进
主固件。临时工程能剥离 UI/主循环干扰，一次只验证一件事；主固件里
同时存在显示刷新、中断和其它任务，失败点会被放大且难隔离。

## 1. 时钟源：寄存器写对了，时钟却没跑对

- 症状：CLOCK 寄存器回读完全正确（`clk_sel=1`、分频字段无误），但焊盘
  实测 CLK 只有约 88~100 kHz，预期 400 kHz，CMD8 超时、卡无响应。
- 根因：`clk_sel=1` 选择 PLL160 时钟源，但固件没把 CPU 时钟拉到
  max 时 PLL160 没使能，模块时钟走 XTAL 路径。寄存器回读正确
  **不能**证明时钟源真的活着。
- 修法：`esp_hal::Config::default().with_cpu_clock(CpuClock::max())`。
  改后焊盘边沿计数 7980/10ms ≈ 399 kHz。
- 教训：外设时钟类问题先测焊盘边沿数，不要信任寄存器回读。

## 2. SYSTEM 复位位：出厂状态就是 asserted

- 症状：上电后 DW_MMC 寄存器读复位值、写不进去（CLKDIV/CLKENA 卡在 0，
  CLOCK 停在复位值 `0x00820200`）。
- 根因：`SYSTEM_PERIP_RST_EN1` 的 `sdio_host_rst`（bit7）上电即 asserted，
  外设核心被按在复位里。
- 修法：清 bit7 释放即可，不需要 assert→deassert 脉冲；注意同一寄存器
  的 `CLK_EN1` bit7 要先使能总线时钟。

## 3. CLKSRC：slot1 时钟源选择有个隐藏副作用

- 症状：初始化命令跑在 16 MHz 未分频时钟上，卡永远不响应。
- 根因：`sdmmc_ll_set_card_clock_div` 写卡分频时顺带把
  `CLKSRC.card1` 置 1（slot1 用分频时钟）。只写 CLKDIV 不写 CLKSRC，
  slot1 拿的是未分频模块时钟。
- 修法：`CLKSRC = (clksrc & !(0x3<<2)) | (1<<2)`，与 IDF 一致。

## 4. GPIO 矩阵常量输入编码：bit7 是引脚选择位

- 症状：卡检测/写保护信号接常量后行为异常（CDETECT 读数不可信）。
- 根因：`FUNC_IN_SEL` 寄存器 bit7=1 表示"按 bits[5:0] 的 GPIO 号路由"；
  常量信号（零 0x3c / 一 0x38）必须 bit7=0、索引放 bits[5:0]，bit6 为反相。
  我们原来写 `SIG_CONST_ZERO | (1<<7)`，等于路由到不存在的 GPIO60。
- 修法：CD=`0x3c`，WP=`0x38|(1<<6)`（反相=未保护），INT=`0x38`。

## 5. CMD55 参数：分配 RCA 前后规则不同

- 症状：CMD7 成功后读 SCR（ACMD51）超时，卡对 CMD55 不理睬。
- 根因：ACMD41 前的 CMD55 arg=0（或 host_ocr）正确；但 RCA 分配后所有
  应用命令的 CMD55 必须带 `RCA<<16`，这张卡不接受 arg=0。
- 修法：`read_data` 的 CMD55 用 `self.rca << 16`；ACMD41 循环仍用 0。

## 6. CSD 响应字序：RESP0 是最后一个字

- 症状：容量显示 11693 MiB，但电脑和文件系统都显示约 30 GiB，
  `free > total` 的逻辑不可能也随之出现。
- 根因：DW_MMC 存 136 位长响应时 RESP0 是末尾 word，CSD 第 0 字节
  实际在 RESP3[31:24]。按 RESP0=MSB 解析得到 C_SIZE=0x5b59，
  正确解析是 0xedc8。
- 修法：字节访问用 `csd[3 - i/4]`。修后 30436 MiB 总量 / 30419 MiB 空闲，
  与电脑一致。

## 7. bitbang 路线走不通，不要再试

- 早期 GPIO 逐位模拟（200 kHz）波形在焊盘上逐位验证无误，卡依然零响应；
  官方 IDF 用 DW_MMC 外设一次通过。
- 结论：这块板子/这张卡只认 DW_MMC 外设路径。复刻时直接以
  `esp_driver_sdmmc` 的 `sdmmc_host_init` / `sdmmc_card_init` 序列为准，
  数据面用 FIFO 即可（不需要 DMA 描述符），卡可见协议一致。

## 8. 初始化序列细节（全部照 IDF）

- CMD52（写 CCCR_CTL=RES）：SD 卡必超时，容忍失败，继续。
- CMD0：`send_init=1,start=1`，**不要** wait_complete（不等待响应，
  只靠 CMD_DONE）；之后 +20 ms。
- CMD8 arg=0x1AA：超时容忍为 v1 卡路径；成功且回显 0xAA 则置 SDHC cap。
  热插拔鲁棒性：CMD0+CMD8 成对重试 3 次（第一次可能被忽略）。
- ACMD41：cclk always-on，300 次重试、3 次硬错误放弃、间隔 10 ms。
- CMD2 → CMD3 → CMD9 → CMD7 →（SDSC 才 CMD16=512）→ ACMD51 读 SCR →
  CMD13 等 READY_FOR_DATA → 切 20 MHz → 重读 SCR 并比对。

## 9. 复位 ≠ 掉电：卡状态跨烧录残留

- espflash 的 USB 复位只复位 MCU，卡一直供电且保持上次固件留下的
  状态（被选中、20 MHz、甚至可能在数据传输中）。软复位后失败、
  官方固件却总能识别，部分原因就在这里：初始化序列对残留状态的
  容忍度有差异（CMD0 是否被 busy 中的卡接受等）。
- 实测残留问题：3 次连续烧录里有 1 次启动 probe 持续失败
  （5 秒重试也不恢复），重烧或断电后恢复。未稳定复现、未定位，
  属已知残留风险。缓解手段只有固件内重试；彻底解决需要卡电源
  循环（本板 SD 电源由 EXIO 控制，官方示例也未在 init 中翻转它）。

## 验证结论

临时工程：CMD8/ACMD41/SCR/CMD17 全部应答，FAT 挂载，列文件，
读文件头 `ID3` 成功。
主固件：`[SD] card detected: 30436 MiB free Some(30419)`，
SD 浏览器与 MP3 播放正常。

## Wedge 闩锁：只能靠真断电恢复（2026-12-24 定论）

反复出现：重启（MCU 复位/USB 重插）后 SD 完全无响应。
焊盘级证据确认与驱动无关：帧完整出线、时钟到达焊盘、
CLOCK 寄存器正确，响应窗口 CMD 全高——卡内部闩锁，
对 CMD0/CMD8/CMD55/CMD12 和 25 ms 自由时钟前导全部静默。
**官方 IDF 固件在同一卡状态下同样失败**
（`send_op_cond (1) returned 0x107 ESP_ERR_TIMEOUT`）；
关 SW1 电池开关真断电再开机后，两边固件立刻恢复。
USB 重插/刷固件不算断电：USB 5V 经 LDO 持续给卡轨供电，
卡状态跨 MCU 复位保持。

结论与缓解：

- 本板无 SD 电源控制（EXIO_PIN4 只是 SD_D3 选择位），
  固件无法复位闩锁卡；恢复 = **拔掉 USB 且** SW1 关 10 秒
  再开（USB 接着时 LDO 持续供卡轨，单切 SW1 不断电；
  2026-12-24 实测官方固件 USB 直刷同样 `0x107` 失败，
  拔 USB+SW1 后两边固件立刻恢复）。
- 探测失败即停卡钟（`stop_card_clock`），重试不持续时钟
  喂卡（IDF deinit 路径）；5 s 重试节奏不变。
- wedge 入口未能单独复现：疑似块传输中途 MCU 复位
  （手动重启/刷机时机），卡停在数据态且后续命令全静默。
  避免在 SD 浏览器/MP3 播放文件头读取期间断电重启。

## 后续：后端切换（2026-12-24）

DW_MMC 手写后端已由 `embedded-sdmmc` 的 `SdCard` SPI 驱动
替换（块设备层，`sd_fs` 不变）。切换报告、验证矩阵与限制
见 `docs/sd-embedded-sdmmc-spi.md`。本文件保留为 DW_MMC
路径的历史踩坑记录。
