//! SDMMC 1-bit probe over the ESP32-S3 SD host peripheral: a faithful
//! register-level port of the ESP-IDF `sdmmc_host` + `sdmmc` init path
//! (slot 1, GPIO matrix routing, 400 kHz probing clock, CMD0 with the
//! peripheral's built-in 80-clock init sequence, then CMD8 -> CMD55 ->
//! ACMD41 -> CMD2 -> CMD3 -> CMD9 -> CMD7). Returns total capacity in
//! MiB parsed from the CSD; failures name the stage that failed.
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

/// Bitbang SD probe over three already-picked pins.
pub struct SdProbe {
    #[allow(dead_code)]
    clk: Flex<'static>,
    #[allow(dead_code)]
    cmd: Flex<'static>,
    #[allow(dead_code)]
    d0: Input<'static>,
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

        Self { clk, cmd, d0 }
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
    /// clock, program dividers (host 10 x card 20 -> 400 kHz from the
    /// 160 MHz PLL), re-enable with low-power gating, response
    /// timeout 255.
    fn set_card_clock_400khz(&self, delay: &mut Delay) {
        clear_bits(SDMMC_BASE, REG_CLKENA, 1 << SLOT);
        self.clock_update(delay);

        // Card divider stage: clksrc.card1 = 1, clkdiv.div1 = 20.
        let clksrc = rd(SDMMC_BASE, REG_CLKSRC);
        wr(SDMMC_BASE, REG_CLKSRC, (clksrc & !(0x3 << 2)) | (1 << 2));
        let clkdiv = rd(SDMMC_BASE, REG_CLKDIV);
        wr(SDMMC_BASE, REG_CLKDIV, (clkdiv & !(0xff << 8)) | (20 << 8));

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

    /// Probe for a card and return its capacity in MiB, or the stage
    /// that failed. Runs the full host bring-up plus the SD init
    /// sequence on every call, so periodic retries while absent are
    /// safe (CMD0 restarts the card).
    pub fn probe(&mut self) -> Result<u32, SdFail> {
        let mut delay = Delay::new();
        self.host_init(&mut delay);

        // CMD0 (GO_IDLE_STATE): no response; peripheral sends the
        // 80-clock init sequence first (send_init). IDF then waits
        // SDMMC_GO_IDLE_DELAY_MS (20 ms).
        self.send_cmd(&mut delay, 0, 0, CmdResp::None)?;
        delay.delay_micros(20_000);

        // CMD8 (SEND_IF_COND): v2 cards echo 0x1AA. A v1 card answers
        // with the error/illegal bits set instead; those proceed
        // down the SDSC path (no HCS in ACMD41).
        let resp = self.send_cmd(&mut delay, 8, 0x1AA, CmdResp::ShortCrc)?;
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
        let _ = self.send_cmd(&mut delay, 7, rca << 16, CmdResp::ShortCrc);
        for _ in 0..1000 {
            if rd(SDMMC_BASE, REG_STATUS) & STATUS_DATA_BUSY == 0 {
                break;
            }
            delay.delay_micros(100);
        }
        Ok(mib)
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
