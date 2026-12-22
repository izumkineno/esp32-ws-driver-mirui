//! SDMMC 1-bit probe over the ESP32-S3 SD host peripheral: a faithful
//! register-level port of the ESP-IDF `sdmmc_host` + `sdmmc` init path
//! (slot 1, GPIO matrix routing, 400 kHz probing clock, CMD0 with the
//! peripheral's built-in 80-clock init sequence, then CMD8 -> CMD55 ->
//! ACMD41 -> CMD2 -> CMD3 -> CMD9 -> CMD7 -> CMD17), returns total
//! capacity in MiB from the CSD plus free MiB when the filesystem
//! exposes it (FAT32 FSInfo free-cluster count, exFAT percent-in-use).
//!
//! The earlier GPIO bitbang version never elicited a response from the
//! reference card despite pad-level-verified waveforms, so the probe
//! now uses the same peripheral path as the official firmware.
//!
//! Pins: CLK=GPIO14, CMD=GPIO17 (bidirectional), D0=GPIO16. SD_D3 is
//! enabled at board bring-up (TCA9554 EXIO_PIN4) so the card is in
//! 1-bit mode; D1..D3 stay unconnected.

use esp_hal::{
    delay::Delay,
    gpio::{Flex, Input, InputConfig, Level, Output, OutputConfig, Pull},
    peripherals::{GPIO14, GPIO16, GPIO17},
};

/// Probe failure stage, for caller-side logging/diagnosis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SdFail {
    /// CMD0 (GO_IDLE) itself failed: no CMD_DONE / timeout error.
    Cmd0Timeout,
    /// CMD8 got no response (no card / dead bus).
    Cmd8Timeout,
    /// CMD8 echo mismatch (not an error/illegal response).
    Cmd8Bad(u32),
    /// CMD55 (ACMD41 prefix) got no response.
    Cmd55Timeout,
    /// CMD55/ACMD41 reported illegal command.
    Acmd41Illegal,
    /// ACMD41 got no response.
    Acmd41Timeout,
    /// ACMD41 never reported initialization complete.
    Acmd41NeverReady,
    /// CMD2 (CID) got no response.
    Cmd2Timeout,
    /// CMD3 got no response.
    Cmd3Timeout,
    /// CMD3 returned a zero RCA.
    BadRca,
    /// CMD9 (CSD) got no response.
    Cmd9Timeout,
    /// CSD parsed to zero capacity.
    CsdEmpty,
    /// CMD17 block read failed (timeout / CRC).
    BlockRead,
    /// Block access attempted before a successful probe selected
    /// the card (no live session to read from).
    NotReady,
}

// ---------------------------------------------------------------------------
// Register map (ESP32-S3): DW_MMC host at 0x6002_8000, clock generator
// register at +0x800, SYSTEM clock/reset at 0x600C_0000, GPIO matrix at
// 0x6000_4000. Offsets/fields mirror the IDF sdmmc_reg/sdmmc_ll headers.

const SDMMC_BASE: usize = 0x6002_8000;
const REG_CTRL: usize = 0x00;
const REG_CLKDIV: usize = 0x08;
const REG_CLKSRC: usize = 0x0c;
const REG_CLKENA: usize = 0x10;
const REG_TMOUT: usize = 0x14;
const REG_CTYPE: usize = 0x18;
const REG_INT_MASK: usize = 0x24;
const REG_CMDARG: usize = 0x28;
const REG_CMD: usize = 0x2c;
const REG_RESP0: usize = 0x30;
const REG_RINTSTS: usize = 0x44;
const REG_STATUS: usize = 0x48;
const REG_BLKSIZ: usize = 0x1c;
const REG_BYTCNT: usize = 0x20;
const REG_FIFO: usize = 0x200;
const REG_VERID: usize = 0x6c;
const REG_CLOCK: usize = 0x800;

const SYSTEM_BASE: usize = 0x600c_0000;
/// SYSTEM_PERIP_CLK_EN1: sdio_host_clk_en is bit 7.
const SYSTEM_PERIP_CLK_EN1: usize = 0x1c;
/// SYSTEM_PERIP_RST_EN1: sdio_host_rst is bit 7.
const SYSTEM_PERIP_RST_EN1: usize = 0x24;
const SDIO_HOST_BIT: u32 = 1 << 7;

const GPIO_BASE: usize = 0x6000_4000;
const GPIO_FUNC_IN_SEL_BASE: usize = 0x154;
const GPIO_FUNC_OUT_SEL_BASE: usize = 0x554;
const GPIO_ENABLE_W1TS: usize = 0x24;

// SDHOST slot-1 (SDMMC_HOST_SLOT_1) GPIO matrix signal indexes.
const SIG_CCLK_OUT: u32 = 173;
const SIG_CCMD: u32 = 179;
const SIG_CDATA0: u32 = 213;
const SIG_CARD_DETECT_N: u32 = 195;
const SIG_CARD_WRITE_PRT: u32 = 197;
const SIG_CARD_INT_N: u32 = 199;
const SIG_CONST_ONE: u32 = 0x38;
const SIG_CONST_ZERO: u32 = 0x3c;

// CMD register fields (sdmmc_hw_cmd_t).
const CMD_INDEX_MASK: u32 = 0x3f;
const CMD_RESPONSE_EXPECT: u32 = 1 << 6;
const CMD_DATA_EXPECTED: u32 = 1 << 9;
const CMD_RESPONSE_LONG: u32 = 1 << 7;
const CMD_CHECK_RESPONSE_CRC: u32 = 1 << 8;
const CMD_WAIT_COMPLETE: u32 = 1 << 13;
const CMD_SEND_INIT: u32 = 1 << 15;
const CMD_UPDATE_CLK_REG: u32 = 1 << 21;
const CMD_USE_HOLD_REG: u32 = 1 << 29;
const CMD_START: u32 = 1 << 31;
const SLOT: u32 = 1;

// RINTSTS bits.
const INT_RESP_ERR: u32 = 1 << 1;
const INT_CMD_DONE: u32 = 1 << 2;
const INT_RCRC: u32 = 1 << 6;
const INT_RTO: u32 = 1 << 8;
const INT_DCRC: u32 = 1 << 7;
const INT_DTO: u32 = 1 << 9;

// STATUS register.
const STATUS_DATA_BUSY: u32 = 1 << 9;

#[inline(always)]
fn rd(base: usize, off: usize) -> u32 {
    // SAFETY: fixed peripheral addresses, word-aligned registers.
    unsafe { core::ptr::read_volatile((base + off) as *const u32) }
}

#[inline(always)]
fn wr(base: usize, off: usize, val: u32) {
    // SAFETY: fixed peripheral addresses, word-aligned registers.
    unsafe { core::ptr::write_volatile((base + off) as *mut u32, val) }
}

#[inline(always)]
fn set_bits(base: usize, off: usize, mask: u32) {
    wr(base, off, rd(base, off) | mask);
}

#[inline(always)]
fn clear_bits(base: usize, off: usize, mask: u32) {
    wr(base, off, rd(base, off) & !mask);
}

/// Probe result: total capacity and, when the on-card filesystem
/// exposes it (FAT32 FSInfo, exFAT percent-in-use), free space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SdInfo {
    pub total_mib: u32,
    pub free_mib: Option<u32>,
}

/// Bitbang SD probe over three already-picked pins.
pub struct SdProbe {
    #[allow(dead_code)]
    clk: Flex<'static>,
    #[allow(dead_code)]
    cmd: Flex<'static>,
    #[allow(dead_code)]
    d0: Input<'static>,
    /// Session state latched by probe(): sector addressing (CCS)
    /// and whether CMD7 selected the card. read_sector() refuses
    /// to run until present.
    ccs: bool,
    present: bool,
}

impl SdProbe {
    /// Build the probe: pads into GPIO input/output sane state, then
    /// route the SDMMC slot-1 signals through the GPIO matrix (the
    /// `configure_pin_gpio_matrix` path ESP-IDF takes when slot pins
    /// are explicitly configured): CLK output-only, CMD/D0
    /// input+output, card-detect tied to constant zero (present),
    /// write-protect tied to constant one inverted (not protected).
    pub fn new(clk: GPIO14<'static>, cmd: GPIO17<'static>, d0: GPIO16<'static>) -> Self {
        let mut clk = Output::new(clk, Level::Low, OutputConfig::default()).into_flex();
        clk.set_input_enable(true);
        let mut cmd = Flex::new(cmd);
        // Order matters: apply_output_config writes the pull bits
        // from OutputConfig (default = no pull), so it must run
        // BEFORE apply_input_config, or the CMD pull-up is cleared.
        cmd.apply_output_config(&OutputConfig::default());
        cmd.apply_input_config(&InputConfig::default().with_pull(Pull::Up));
        cmd.set_input_enable(true);
        cmd.set_output_enable(true);
        cmd.set_high();
        let d0 = Input::new(d0, InputConfig::default().with_pull(Pull::Up));

        // GPIO matrix: peripheral outputs onto pads (no inversion,
        // output always enabled -- esp_rom_gpio_connect_out_signal
        // with out_inv=false, oen_inv=false; it also sets the GPIO
        // enable bits, replicated by the W1TS write below).
        let out_sel = |pin: u32, sig: u32| {
            wr(GPIO_BASE, GPIO_FUNC_OUT_SEL_BASE + pin as usize * 4, sig);
        };
        let in_sel = |sig: u32, val: u32| {
            wr(GPIO_BASE, GPIO_FUNC_IN_SEL_BASE + sig as usize * 4, val);
        };
        out_sel(14, SIG_CCLK_OUT);
        out_sel(17, SIG_CCMD);
        out_sel(16, SIG_CDATA0);
        // func_in_sel_cfg bits: func_sel[5:0] | sig_in_inv(6) | sig_in_sel(7).
        in_sel(SIG_CCMD, 17 | (1 << 7));
        in_sel(SIG_CDATA0, 16 | (1 << 7));
        in_sel(SIG_CARD_DETECT_N, SIG_CONST_ZERO | (1 << 7));
        in_sel(SIG_CARD_WRITE_PRT, SIG_CONST_ONE | (1 << 6) | (1 << 7));
        in_sel(SIG_CARD_INT_N, SIG_CONST_ONE | (1 << 7));
        wr(GPIO_BASE, GPIO_ENABLE_W1TS, (1 << 14) | (1 << 16) | (1 << 17));

        Self { clk, cmd, d0, ccs: false, present: false }
    }

    /// Program the two-stage clock generator like
    /// `sdmmc_host_set_clk_div(src=PLL160M, div)` +
    /// `sdmmc_ll_init_phase_delay`, then the 10 us settle IDF waits.
    fn set_host_clock_div(&self, delay: &mut Delay, div: u32) {
        debug_assert!((2..=16).contains(&div));
        let l = div - 1;
        let h = div / 2 - 1;
        let val = 1u32 // phase_dout = 1 (90 deg, per sdmmc_ll_init_phase_delay)
            | (h << 9)
            | (l << 13)
            | (l << 17)
            | (1 << 23); // clk_sel = 1 (PLL 160 MHz)
        wr(SDMMC_BASE, REG_CLOCK, val);
        delay.delay_micros(10);
    }

    /// Wait for the CIU to accept a command (`start_command` self-clears).
    fn wait_command_taken(&self, delay: &mut Delay) -> bool {
        for _ in 0..10_000 {
            if rd(SDMMC_BASE, REG_CMD) & CMD_START == 0 {
                return true;
            }
            delay.delay_micros(10);
        }
        false
    }

    /// Clock-update pseudo-command (`sdmmc_host_clock_update_command`):
    /// pushes CLKDIV/CLKENA changes into the CIU. Completion is the
    /// command being taken, mirroring IDF (no CMD_DONE wait there);
    /// a short settle covers the register update latency.
    fn clock_update(&self, delay: &mut Delay) {
        let _ = self.wait_command_taken(delay);
        wr(SDMMC_BASE, REG_CMDARG, 0);
        let cmd = CMD_UPDATE_CLK_REG
            | CMD_WAIT_COMPLETE
            | CMD_USE_HOLD_REG
            | (SLOT << 16)
            | CMD_START;
        wr(SDMMC_BASE, REG_CMD, cmd);
        let _ = self.wait_command_taken(delay);
        delay.delay_micros(100);
    }

    /// `sdmmc_host_set_card_clk(slot=1, 400 kHz)` port: disable card
    /// clock, program dividers (host 10 x card 40 -> 400 kHz from the
    /// 160 MHz PLL), re-enable with low-power gating, response
    /// timeout 255.
    fn set_card_clock_400khz(&self, delay: &mut Delay) {
        clear_bits(SDMMC_BASE, REG_CLKENA, 1 << SLOT);
        self.clock_update(delay);

        // Card divider stage: clksrc.card1 = 1, clkdiv.div1 = 40 (host 10 x card 40 = 400 kHz from 160 MHz init clock; 20 gave 800 kHz, above spec, which a hot-inserted card in a bad state may not answer).
        let clksrc = rd(SDMMC_BASE, REG_CLKSRC);
        wr(SDMMC_BASE, REG_CLKSRC, (clksrc & !(0x3 << 2)) | (1 << 2));
        let clkdiv = rd(SDMMC_BASE, REG_CLKDIV);
        wr(SDMMC_BASE, REG_CLKDIV, (clkdiv & !(0xff << 8)) | (40 << 8));

        self.set_host_clock_div(delay, 10);
        self.clock_update(delay);

        set_bits(SDMMC_BASE, REG_CLKENA, (1 << SLOT) | (1 << (16 + SLOT)));
        self.clock_update(delay);

        // Response timeout: highest value, as in IDF.
        let tmout = rd(SDMMC_BASE, REG_TMOUT);
        wr(SDMMC_BASE, REG_TMOUT, (tmout & !0xff) | 255);
    }

    /// Host bring-up mirroring `sdmmc_host_init` + slot init at
    /// width 1: bus-clock enable, SYSTEM reset pulse, initial
    /// divider 2, controller/DMA/FIFO reset with bounded wait,
    /// interrupts masked off (we poll raw RINTSTS), 1-bit bus.
    fn host_init(&self, delay: &mut Delay) {
        set_bits(SYSTEM_BASE, SYSTEM_PERIP_CLK_EN1, SDIO_HOST_BIT);
        set_bits(SYSTEM_BASE, SYSTEM_PERIP_RST_EN1, SDIO_HOST_BIT);
        clear_bits(SYSTEM_BASE, SYSTEM_PERIP_RST_EN1, SDIO_HOST_BIT);

        self.set_host_clock_div(delay, 2);

        // ctrl resets: controller(0) | fifo(1) | dma(2); self-clearing.
        set_bits(SDMMC_BASE, REG_CTRL, 0x7);
        for _ in 0..10_000 {
            if rd(SDMMC_BASE, REG_CTRL) & 0x7 == 0 {
                break;
            }
            delay.delay_micros(10);
        }

        wr(SDMMC_BASE, REG_INT_MASK, 0);
        wr(SDMMC_BASE, REG_RINTSTS, 0xffff_ffff);
        // CTYPE: 1-bit mode (card_width bit for slot 1 clear).
        clear_bits(SDMMC_BASE, REG_CTYPE, 1 << SLOT);

        self.set_card_clock_400khz(delay);
    }

    /// Send one command and poll for completion like the IDF event
    /// loop: CMD_DONE with error-bit evaluation (RTO always,
    /// RCRC only when `expect` checks CRC, RESP_ERR index mismatch).
    /// Returns the response words on success.
    fn send_cmd(
        &self,
        delay: &mut Delay,
        index: u32,
        arg: u32,
        expect: CmdResp,
    ) -> Result<[u32; 4], SdFail> {
        if !self.wait_command_taken(delay) {
            return Err(SdFail::Cmd8Timeout);
        }
        wr(SDMMC_BASE, REG_RINTSTS, 0xffff_ffff);
        wr(SDMMC_BASE, REG_CMDARG, arg);
        let mut cmd = index & CMD_INDEX_MASK
            | (SLOT << 16)
            | CMD_USE_HOLD_REG
            | CMD_START;
        match expect {
            CmdResp::None => {
                if index == 0 {
                    // MMC_GO_IDLE_STATE: peripheral first sends the
                    // 80-clock init sequence (make_hw_cmd sets
                    // send_init only for CMD0), wait_complete = 0.
                    cmd |= CMD_SEND_INIT;
                }
            }
            CmdResp::ShortCrc => {
                cmd |= CMD_RESPONSE_EXPECT | CMD_CHECK_RESPONSE_CRC | CMD_WAIT_COMPLETE;
            }
            CmdResp::Short => {
                cmd |= CMD_RESPONSE_EXPECT | CMD_WAIT_COMPLETE;
            }
            CmdResp::LongCrc => {
                cmd |= CMD_RESPONSE_EXPECT
                    | CMD_RESPONSE_LONG
                    | CMD_CHECK_RESPONSE_CRC
                    | CMD_WAIT_COMPLETE;
            }
        }
        wr(SDMMC_BASE, REG_CMD, cmd);

        // Poll raw status (IDF waits on the masked event queue with
        // a 1000 ms default timeout; 200 ms is ample at 400 kHz and
        // keeps absent-card probes snappy).
        let mut status = 0u32;
        for _ in 0..2000 {
            status = rd(SDMMC_BASE, REG_RINTSTS);
            if status & (INT_CMD_DONE | INT_RTO | INT_RCRC | INT_RESP_ERR) != 0 {
                break;
            }
            delay.delay_micros(100);
        }
        if status & INT_RTO != 0 {
            return Err(SdFail::Cmd8Timeout);
        }
        if matches!(expect, CmdResp::ShortCrc | CmdResp::LongCrc)
            && status & INT_RCRC != 0
        {
            return Err(SdFail::Cmd8Timeout);
        }
        if status & INT_RESP_ERR != 0 {
            return Err(SdFail::Cmd8Bad(rd(SDMMC_BASE, REG_RESP0)));
        }
        if status & INT_CMD_DONE == 0 {
            return Err(SdFail::Cmd8Timeout);
        }
        Ok([
            rd(SDMMC_BASE, REG_RESP0),
            rd(SDMMC_BASE, REG_RESP0 + 4),
            rd(SDMMC_BASE, REG_RESP0 + 8),
            rd(SDMMC_BASE, REG_RESP0 + 12),
        ])
    }

    /// Read one 512-byte block (CMD17) through the PIO FIFO: poll
    /// STATUS.fifo_count and pop words from the FIFO port until the
    /// block is full, then wait for DTO. `arg` is already in card
    /// addressing (block number for SDHC, byte address for SDSC).
    fn read_block(&self, delay: &mut Delay, arg: u32, buf: &mut [u8]) -> Result<(), SdFail> {
        debug_assert_eq!(buf.len(), 512);
        if !self.wait_command_taken(delay) {
            return Err(SdFail::BlockRead);
        }
        wr(SDMMC_BASE, REG_RINTSTS, 0xffff_ffff);
        // FIFO reset (ctrl.fifo_reset, self-clearing).
        set_bits(SDMMC_BASE, REG_CTRL, 1 << 1);
        for _ in 0..10_000 {
            if rd(SDMMC_BASE, REG_CTRL) & (1 << 1) == 0 {
                break;
            }
            delay.delay_micros(10);
        }
        wr(SDMMC_BASE, REG_BLKSIZ, buf.len() as u32);
        wr(SDMMC_BASE, REG_BYTCNT, buf.len() as u32);
        wr(SDMMC_BASE, REG_CMDARG, arg);
        let cmd = 17
            | (SLOT << 16)
            | CMD_USE_HOLD_REG
            | CMD_RESPONSE_EXPECT
            | CMD_CHECK_RESPONSE_CRC
            | CMD_DATA_EXPECTED
            | CMD_WAIT_COMPLETE
            | CMD_START;
        wr(SDMMC_BASE, REG_CMD, cmd);

        let mut filled = 0usize;
        for _ in 0..5000 {
            let st = rd(SDMMC_BASE, REG_RINTSTS);
            if st & (INT_RTO | INT_RCRC | INT_DCRC | INT_RESP_ERR) != 0 {
                return Err(SdFail::BlockRead);
            }
            let mut count = ((rd(SDMMC_BASE, REG_STATUS) >> 17) & 0x1FFF) as usize;
            while count > 0 && filled < buf.len() {
                let w = rd(SDMMC_BASE, REG_FIFO).to_le_bytes();
                let n = (buf.len() - filled).min(4);
                buf[filled..filled + n].copy_from_slice(&w[..n]);
                filled += n;
                count -= 1;
            }
            if filled >= buf.len() {
                break;
            }
            delay.delay_micros(100);
        }
        if filled < buf.len() {
            return Err(SdFail::BlockRead);
        }
        // Drain to data-transfer-over; a data CRC error still fails.
        for _ in 0..1000 {
            let st = rd(SDMMC_BASE, REG_RINTSTS);
            if st & INT_DCRC != 0 {
                return Err(SdFail::BlockRead);
            }
            if st & INT_DTO != 0 {
                break;
            }
            delay.delay_micros(100);
        }
        Ok(())
    }

    /// Free space in MiB from the on-card filesystem, if readable:
    /// volume boot sector at LBA 0 (or behind an MBR partition),
    /// then FAT32 FSInfo or exFAT percent-in-use. Any failure or
    /// unsupported layout yields None (capacity-only display).
    fn read_free_mib(&self, delay: &mut Delay, ccs: bool) -> Option<u32> {
        let addr = |lba: u32| if ccs { lba } else { lba * 512 };
        let mut sector0 = [0u8; 512];
        self.read_block(delay, addr(0), &mut sector0).ok()?;
        let vol_lba = volume_lba(&sector0)?;
        let mut vol = [0u8; 512];
        if vol_lba == 0 {
            vol.copy_from_slice(&sector0);
        } else {
            self.read_block(delay, addr(vol_lba), &mut vol).ok()?;
        }
        if &vol[3..11] == b"EXFAT   " {
            return exfat_free_mib(&vol);
        }
        if u16le(&vol, 11) != 512 {
            return None;
        }
        let fsinfo_sector = u32::from(u16le(&vol, 48));
        if fsinfo_sector == 0 || fsinfo_sector > 16 {
            return None;
        }
        let mut fsinfo = [0u8; 512];
        self.read_block(delay, addr(vol_lba + fsinfo_sector), &mut fsinfo)
            .ok()?;
        fat32_free_mib(&vol, &fsinfo)
    }

    /// Probe for a card and return its capacity in MiB, or the stage
    /// that failed. Runs the full host bring-up plus the SD init
    /// sequence on every call, so periodic retries while absent are
    /// safe (CMD0 restarts the card).
    pub fn probe(&mut self) -> Result<SdInfo, SdFail> {
        let mut delay = Delay::new();
        self.present = false;
        self.ccs = false;
        self.host_init(&mut delay);

        // CMD0 (GO_IDLE_STATE): no response; peripheral sends the
        // 80-clock init sequence first (send_init). IDF then waits
        // SDMMC_GO_IDLE_DELAY_MS (20 ms).
        // CMD0 + CMD8, retried as a pair: a card that powered up
        // mid-probe (hot insertion) or missed the first 80-clock
        // sequence may ignore the first CMD8; re-issuing CMD0
        // (with its hardware 80-clock init) recovers it.
        let mut resp = [0u32; 4];
        let mut ok8 = false;
        for _ in 0..3 {
            self.send_cmd(&mut delay, 0, 0, CmdResp::None).map_err(|_| SdFail::Cmd0Timeout)?;
            delay.delay_micros(20_000);
            match self.send_cmd(&mut delay, 8, 0x1AA, CmdResp::ShortCrc) {
                Ok(r) => {
                    resp = r;
                    ok8 = true;
                    break;
                }
                Err(e) => {
                    esp_println::println!(
                        "[SD] CMD8 fail {:?} RINTSTS={:#010x} STATUS={:#010x} RESP0={:#010x}",
                        e,
                        rd(SDMMC_BASE, REG_RINTSTS),
                        rd(SDMMC_BASE, REG_STATUS),
                        rd(SDMMC_BASE, REG_RESP0)
                    );
                    delay.delay_micros(50_000);
                }
            }
        }
        if !ok8 {
            return Err(SdFail::Cmd8Timeout);
        }
        let r7 = resp[0];
        let hcs = if r7 & 0x8000_0040 != 0 {
            false // error or illegal-command: v1 card
        } else if r7 & 0xFFF == 0x1AA {
            true
        } else {
            return Err(SdFail::Cmd8Bad(r7));
        };

        // ACMD41 (SD_SEND_OP_COND) loop, mirroring IDF tolerances:
        // up to 300 tries with 10 ms settle, give up after 3 hard
        // errors. OCR bit 31 set means initialization complete.
        let acmd41_arg: u32 = if hcs { 0x4030_0000 } else { 0x0030_0000 };
        let mut ready = false;
        let mut ccs = false;
        let mut errors = 0u32;
        for _ in 0..300 {
            match self.send_cmd(&mut delay, 55, 0, CmdResp::ShortCrc) {
                Ok(r) => {
                    if r[0] & (1 << 5) == 0 {
                        return Err(SdFail::Acmd41Illegal);
                    }
                }
                Err(_) => {
                    errors += 1;
                    if errors >= 3 {
                        return Err(SdFail::Cmd55Timeout);
                    }
                    delay.delay_micros(10_000);
                    continue;
                }
            }
            match self.send_cmd(&mut delay, 41, acmd41_arg, CmdResp::Short) {
                Ok(r) => {
                    if r[0] & 0x8000_0000 != 0 {
                        ccs = r[0] & (1 << 30) != 0;
                        ready = true;
                        break;
                    }
                }
                Err(_) => {
                    errors += 1;
                    if errors >= 3 {
                        return Err(SdFail::Acmd41Timeout);
                    }
                }
            }
            delay.delay_micros(10_000);
        }
        if !ready {
            return Err(SdFail::Acmd41NeverReady);
        }
        self.ccs = ccs;

        // CMD2 (ALL_SEND_CID): R2, contents not needed.
        self.send_cmd(&mut delay, 2, 0, CmdResp::LongCrc)
            .map_err(|_| SdFail::Cmd2Timeout)?;

        // CMD3 (SEND_RELATIVE_ADDR): R6, RCA in bits 31:16. IDF
        // retries once if the first RCA reads zero.
        let mut rca = 0u32;
        for _ in 0..2 {
            let resp = self
                .send_cmd(&mut delay, 3, 0, CmdResp::ShortCrc)
                .map_err(|_| SdFail::Cmd3Timeout)?;
            rca = resp[0] >> 16;
            if rca != 0 {
                break;
            }
        }
        if rca == 0 {
            return Err(SdFail::BadRca);
        }

        // CMD9 (SEND_CSD): R2 payload words -> CSD bytes. The host
        // stores the response MSB-first across RESP3..RESP0 (first
        // payload byte at RESP3[31:24]).
        let resp = self
            .send_cmd(&mut delay, 9, rca << 16, CmdResp::LongCrc)
            .map_err(|_| SdFail::Cmd9Timeout)?;
        let mut csd = [0u8; 16];
        for (i, w) in resp.iter().rev().enumerate() {
            csd[i * 4] = (w >> 24) as u8;
            csd[i * 4 + 1] = (w >> 16) as u8;
            csd[i * 4 + 2] = (w >> 8) as u8;
            csd[i * 4 + 3] = *w as u8;
        }
        let mib = csd_capacity_mib(&csd);
        if mib == 0 {
            return Err(SdFail::CsdEmpty);
        }

        // CMD7 (SELECT_CARD): select and drain any busy period.
        // The capacity is already known; select failure does not
        // invalidate the probe result.
        self.present = self.send_cmd(&mut delay, 7, rca << 16, CmdResp::ShortCrc).is_ok();
        for _ in 0..1000 {
            if rd(SDMMC_BASE, REG_STATUS) & STATUS_DATA_BUSY == 0 {
                break;
            }
            delay.delay_micros(100);
        }
        // Filesystem free space (best effort; never fails probe).
        let free_mib = self.read_free_mib(&mut delay, ccs);
        Ok(SdInfo {
            total_mib: mib,
            free_mib,
        })
    }

    /// Read one 512-byte sector by LBA on the probed card session.
    /// Fails with NotReady until probe() has selected the card
    /// (CMD7); SDSC cards take a checked byte-address argument.
    pub fn read_sector(&mut self, lba: u32, buf: &mut [u8; 512]) -> Result<(), SdFail> {
        if !self.present {
            return Err(SdFail::NotReady);
        }
        let arg = if self.ccs {
            lba
        } else {
            lba.checked_mul(512).ok_or(SdFail::BlockRead)?
        };
        let mut delay = Delay::new();
        self.read_block(&mut delay, arg, buf)
    }
}

impl crate::drivers::sd_fs::BlockDev for SdProbe {
    fn read_sector(&mut self, lba: u32, buf: &mut [u8; 512]) -> Result<(), crate::drivers::sd_fs::FsErr> {
        self.read_sector(lba, buf)
            .map_err(|_| crate::drivers::sd_fs::FsErr::Io)
    }
}

/// Expected response shape for [`SdProbe::send_cmd`], mirroring the
/// IDF `SCF_RSP_*` flag combinations used by the init sequence.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CmdResp {
    /// R0 (CMD0): no response expected.
    None,
    /// R1/R6/R7: short response with CRC check.
    ShortCrc,
    /// R3 (ACMD41): short response, no CRC check.
    Short,
    /// R2 (CMD2/CMD9): long response with CRC check.
    LongCrc,
}

/// Total capacity in MiB from a 16-byte CSD register.
/// SDHC (structure v2): C_SIZE counts 512 KiB units, so
/// sectors = (C_SIZE+1) * 1024 and MiB = sectors / 2048, with
/// C_SIZE at bytes 7 (low 6 bits), 8, 9. Standard-density (v1):
/// byte count = (C_SIZE+1) * 2^(MULT+2) * 2^BL_LEN.
fn csd_capacity_mib(csd: &[u8; 16]) -> u32 {
    if csd[0] >> 6 == 1 {
        let units =
            (((csd[7] & 0x3F) as u64) << 16 | (csd[8] as u64) << 8 | csd[9] as u64) + 1;
        (units / 2) as u32
    } else {
        let bl_len = 1u64 << ((csd[9] >> 4) & 0xF);
        let c_size = (((csd[6] & 0x3) as u64) << 10)
            | ((csd[7] as u64) << 2)
            | ((csd[8] as u64) >> 6);
        let mult_bits = (((csd[9] & 0x3) as u64) << 1) | ((csd[10] as u64) >> 7);
        let mult = 1u64 << (mult_bits + 2);
        let bytes = (c_size + 1) * mult * bl_len;
        (bytes / (1024 * 1024)) as u32
    }
}

fn u16le(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn u32le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// LBA of the volume boot sector: 0 for a superfloppy layout, the
/// first partition's LBA start behind an MBR. A plausible BPB
/// (jump opcode + power-of-two sector size + nonzero clusters)
/// wins over the MBR signature, since FAT boot sectors also end
/// in 0x55AA.
fn volume_lba(b: &[u8; 512]) -> Option<u32> {
    let bps = u16le(b, 11);
    let plausible_bpb = (b[0] == 0xEB || b[0] == 0xE9)
        && (512..=4096).contains(&bps)
        && bps.is_power_of_two()
        && b[13] != 0;
    if plausible_bpb {
        return Some(0);
    }
    if b[510] == 0x55 && b[511] == 0xAA {
        let ptype = b[446 + 4];
        let lba = u32le(b, 446 + 8);
        if ptype != 0 && lba > 0 {
            return Some(lba);
        }
    }
    None
}

/// FAT32 free MiB from the FSInfo sector (free cluster count at
/// offset 488, guarded by both signatures and the BPB cluster
/// total). None for FAT12/16 (no FSInfo) or any inconsistency.
fn fat32_free_mib(vol: &[u8; 512], fsinfo: &[u8; 512]) -> Option<u32> {
    if u32le(fsinfo, 0) != 0x4161_5252 || u32le(fsinfo, 484) != 0x6141_7272 {
        return None;
    }
    let free_clusters = u64::from(u32le(fsinfo, 488));
    if free_clusters == 0xFFFF_FFFF {
        return None;
    }
    let spc = u64::from(vol[13]);
    if spc == 0 {
        return None;
    }
    let reserved = u64::from(u16le(vol, 14));
    let nfats = u64::from(vol[16]);
    let total16 = u64::from(u16le(vol, 19));
    let total32 = u64::from(u32le(vol, 32));
    let total = if total16 > 0 { total16 } else { total32 };
    let fat_size = u64::from(u32le(vol, 36));
    let data_sectors = total.checked_sub(reserved + nfats * fat_size)?;
    let clusters = data_sectors / spc;
    if clusters == 0 || free_clusters > clusters {
        return None;
    }
    // Bytes/sector is 512 here (checked by the caller).
    Some(((free_clusters * spc * 512) / (1024 * 1024)) as u32)
}

/// exFAT free MiB from the boot sector's PercentInUse byte
/// (offset 112) over the cluster heap (cluster count at 92,
/// sector/cluster shifts at 108/109).
fn exfat_free_mib(vol: &[u8; 512]) -> Option<u32> {
    let pct_in_use = u64::from(vol[112]);
    let clusters = u64::from(u32le(vol, 92));
    let shift = u32::from(vol[108]) + u32::from(vol[109]);
    if pct_in_use > 100 || clusters == 0 || shift > 31 {
        return None;
    }
    let total_mib = clusters * (1u64 << shift) / (1024 * 1024);
    Some((total_mib * (100 - pct_in_use) / 100) as u32)
}
