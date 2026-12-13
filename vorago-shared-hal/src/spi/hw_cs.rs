//! A chip behind a hardware chip select, as an [embedded_hal::spi::SpiDevice].
//!
//! The bus operations of [Spi] each run as one block-mode frame, which ends with the chip select
//! raised. [HwCsDevice] runs a whole transaction as one frame instead, as
//! [embedded_hal::spi::SpiDevice] requires. Between operations the bus stalls with the chip
//! select held low, which needs `bm_stall`. The [Spi] constructors enable it.
use core::{
    cell::{Cell, RefCell},
    convert::Infallible,
};

use embedded_hal::{
    delay::DelayNs,
    spi::{ErrorType, Mode, Operation, SpiDevice},
};

use super::{
    BMSKIPDATA_MASK, BMSTART_BMSTOP_MASK, FIFO_DEPTH, HwChipSelectId, Spi, SpiLowLevel as _,
    SpiWord, regs::Data,
};

/// Access to the [Spi] of a [HwCsDevice], either owned or shared with other devices.
pub trait Bus<Word> {
    /// Runs `f` with exclusive access to the bus.
    fn with<R>(&mut self, f: impl FnOnce(&mut Spi<Word>) -> R) -> R;
}

impl<Word> Bus<Word> for Spi<Word> {
    fn with<R>(&mut self, f: impl FnOnce(&mut Spi<Word>) -> R) -> R {
        f(self)
    }
}

impl<Word> Bus<Word> for &RefCell<Spi<Word>> {
    fn with<R>(&mut self, f: impl FnOnce(&mut Spi<Word>) -> R) -> R {
        f(&mut self.borrow_mut())
    }
}

/// Delay for devices whose drivers never put a delay into a transaction. Panics if one does.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoDelay;

impl DelayNs for NoDelay {
    fn delay_ns(&mut self, _ns: u32) {
        panic!("this SPI device has no delay");
    }
}

impl embedded_hal_async::delay::DelayNs for NoDelay {
    async fn delay_ns(&mut self, _ns: u32) {
        panic!("this SPI device has no delay");
    }
}

/// See the [module documentation](self).
pub struct HwCsDevice<B, D = NoDelay> {
    bus: B,
    cs: HwChipSelectId,
    /// Set before every transaction, for buses shared with chips that need another mode.
    mode: Option<Mode>,
    delay: D,
}

impl<B> HwCsDevice<B> {
    /// `mode` is set before every transaction if given.
    pub fn new(bus: B, cs: HwChipSelectId, mode: Option<Mode>) -> Self {
        Self::new_with_delay(bus, cs, mode, NoDelay)
    }
}

impl<B, D> HwCsDevice<B, D> {
    /// For drivers that put delays into their transactions.
    pub fn new_with_delay(bus: B, cs: HwChipSelectId, mode: Option<Mode>, delay: D) -> Self {
        Self {
            bus,
            cs,
            mode,
            delay,
        }
    }

    /// Gives the bus back.
    pub fn release(self) -> B {
        self.bus
    }
}

impl<B, D> ErrorType for HwCsDevice<B, D> {
    type Error = Infallible;
}

impl<Word: SpiWord, B: Bus<Word>, D: DelayNs> SpiDevice<Word> for HwCsDevice<B, D> {
    fn transaction(&mut self, operations: &mut [Operation<'_, Word>]) -> Result<(), Infallible> {
        let Self {
            bus,
            cs,
            mode,
            delay,
        } = self;
        bus.with(|spi| {
            if let Some(mode) = *mode {
                spi.configure_mode(mode);
            }
            spi.configure_hw_cs(*cs);
            spi.flush();
            Frame::new(spi, operations).run(operations, delay);
        });
        Ok(())
    }
}

/// Number of words an operation clocks.
pub(super) fn operation_len<Word>(operation: &Operation<'_, Word>) -> usize {
    match operation {
        Operation::Read(words) => words.len(),
        Operation::Write(words) => words.len(),
        Operation::Transfer(read, write) => read.len().max(write.len()),
        Operation::TransferInPlace(words) => words.len(),
        Operation::DelayNs(_) => 0,
    }
}

/// How a transaction's frame ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FrameEnd {
    /// No words, so no frame.
    Empty,
    /// The operation at this index ends the frame with its last word.
    LastWordOf(usize),
    /// Delays follow the last word. A word without data ends the frame after them.
    AfterDelays,
}

impl FrameEnd {
    pub(super) fn of<Word>(operations: &[Operation<'_, Word>]) -> Self {
        let Some(last) = operations.iter().rposition(|op| operation_len(op) > 0) else {
            return Self::Empty;
        };
        let delay_follows = operations[last + 1..]
            .iter()
            .any(|op| matches!(op, Operation::DelayNs(_)));
        if delay_follows {
            Self::AfterDelays
        } else {
            Self::LastWordOf(last)
        }
    }
}

/// Ends an open frame without clocking a word.
pub(super) const SKIP_DATA_STOP: Data =
    Data::new_with_raw_value(BMSTART_BMSTOP_MASK | BMSKIPDATA_MASK);

struct Frame<'spi, Word> {
    spi: &'spi mut Spi<Word>,
    end: FrameEnd,
}

impl<'spi, Word: SpiWord> Frame<'spi, Word> {
    fn new(spi: &'spi mut Spi<Word>, operations: &[Operation<'_, Word>]) -> Self {
        Self {
            spi,
            end: FrameEnd::of(operations),
        }
    }

    fn run(mut self, operations: &mut [Operation<'_, Word>], delay: &mut impl DelayNs) {
        let fill = self.spi.fill_word();
        for (index, operation) in operations.iter_mut().enumerate() {
            let ends_frame = self.end == FrameEnd::LastWordOf(index);
            match operation {
                Operation::Read(words) => {
                    self.exchange(words.len(), ends_frame, |_| fill, |i, w| words[i] = w)
                }
                Operation::Write(words) => {
                    self.exchange(words.len(), ends_frame, |i| words[i], |_, _| {})
                }
                Operation::Transfer(read, write) => self.exchange(
                    read.len().max(write.len()),
                    ends_frame,
                    |i| write.get(i).copied().unwrap_or(fill),
                    |i, w| {
                        if let Some(slot) = read.get_mut(i) {
                            *slot = w;
                        }
                    },
                ),
                Operation::TransferInPlace(words) => {
                    // A word is only read back after it was sent, so sharing the buffer is safe.
                    let words = Cell::from_mut(&mut **words).as_slice_of_cells();
                    self.exchange(
                        words.len(),
                        ends_frame,
                        |i| words[i].get(),
                        |i, w| words[i].set(w),
                    )
                }
                // The previous operation read back all its words, so the bus stalls here.
                Operation::DelayNs(ns) => delay.delay_ns(*ns),
            }
        }
        if self.end == FrameEnd::AfterDelays {
            self.spi.regs.write_data(SKIP_DATA_STOP);
            self.spi.flush();
        }
    }

    /// Returns once all `len` words were read back.
    fn exchange(
        &mut self,
        len: usize,
        ends_frame: bool,
        tx: impl Fn(usize) -> Word,
        mut rx: impl FnMut(usize, Word),
    ) {
        let (mut tx_idx, mut rx_idx) = (0, 0);
        while rx_idx < len {
            // Every sent word produces a received word, and a full RX FIFO does not stall the
            // clock. Limiting unread words to the FIFO depth makes an overrun impossible.
            if tx_idx < len && tx_idx - rx_idx < FIFO_DEPTH {
                let mut word: u32 = tx(tx_idx).into();
                if ends_frame && tx_idx == len - 1 {
                    word |= BMSTART_BMSTOP_MASK;
                }
                if self.spi.write_fifo(word).is_ok() {
                    tx_idx += 1;
                }
            }
            if let Ok(word) = self.spi.read_fifo() {
                rx(rx_idx, Word::from_raw(word));
                rx_idx += 1;
            }
        }
    }
}
