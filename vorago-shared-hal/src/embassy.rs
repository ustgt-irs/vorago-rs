use core::cell::{Cell, RefCell};

use crate::{
    enable_nvic_interrupt, pac,
    timer::{
        TimId, TimInstance, assert_tim_reset_for_cycles, enable_tim_clk,
        regs::{EnableControl, MmioRegisters},
    },
};
use critical_section::{CriticalSection, Mutex};
use embassy_time_driver::TICK_HZ;
use embassy_time_driver::{Driver, time_driver_impl};
use embassy_time_queue_utils::Queue;
use once_cell::sync::OnceCell;
use portable_atomic::{AtomicU32, Ordering};

#[cfg(feature = "vor1x")]
use crate::time::Hertz;
#[cfg(feature = "vor1x")]
use crate::{PeripheralSelect, enable_peripheral_clock};

/// Timekeeper configuration which remains fixed after initialization, see [`TimekeeperConfig`].
static TIMEKEEPER_CONFIG: OnceCell<TimekeeperConfig> = OnceCell::new();
static TIMEKEEPER_TIM: OnceCell<TimId> = OnceCell::new();
static TIMEKEEPER_IRQ: OnceCell<pac::Interrupt> = OnceCell::new();
static ALARM_TIM: OnceCell<TimId> = OnceCell::new();

time_driver_impl!(
    static TIME_DRIVER: TimerDriver = TimerDriver {
        periods: AtomicU32::new(0),
        alarms: Mutex::new(AlarmState::new()),
        queue: Mutex::new(RefCell::new(Queue::new())),
});

/// Expose the time driver so the user can specify the IRQ handlers themselves.
pub fn time_driver() -> &'static TimerDriver {
    &TIME_DRIVER
}

struct AlarmState {
    timestamp: Cell<u64>,
}

impl AlarmState {
    const fn new() -> Self {
        Self {
            timestamp: Cell::new(u64::MAX),
        }
    }
}

unsafe impl Send for AlarmState {}

/// [`TICK_HZ`] as a u32. Checked at compile time.
const TICK_HZ_U32: u32 = {
    assert!(
        TICK_HZ <= u32::MAX as u64,
        "embassy TICK_HZ does not fit in u32"
    );
    TICK_HZ as u32
};

/// One timekeeper period is a whole number of embassy ticks, so [`TimerDriver::now`] needs no
/// 64-bit division.
///
/// A 64-bit division is slow in software on Cortex-M0, and with a period of
/// exactly 2^32 ticks, the fast path ends after the first counter overflow.
struct TimekeeperConfig {
    /// Timer ticks per embassy tick.
    timer_ticks_per_embassy_tick: u32,
    /// Embassy ticks per period. This is the largest amount of embassy ticks that fits into
    /// the [u32] counter.
    embassy_ticks_per_period: u32,
    /// Counter reset value. A period has `reset_value + 1` timer ticks.
    reset_value: u32,
}

impl TimekeeperConfig {
    fn new(timer_clock_hz: u32) -> Self {
        assert!(
            TICK_HZ_U32 <= timer_clock_hz,
            "embassy TICK_HZ is higher than the timer clock"
        );
        let timer_ticks_per_embassy_tick = timer_clock_hz / TICK_HZ_U32;
        let embassy_ticks_per_period = u32::MAX / timer_ticks_per_embassy_tick;
        Self {
            timer_ticks_per_embassy_tick,
            embassy_ticks_per_period,
            reset_value: embassy_ticks_per_period * timer_ticks_per_embassy_tick - 1,
        }
    }

    /// Embassy timestamp at the given period.
    ///
    /// One period is a timer reset for the given timekeeper configuration, so this is just the
    /// periods times the embassy ticks per period.
    fn ticks_at_period(&self, period: u32) -> u64 {
        period as u64 * self.embassy_ticks_per_period as u64
    }

    /// `irq_pending` must be read after `count`. If it is set and the count is in the first
    /// half, the counter reloaded but the IRQ has not incremented `period` yet.
    fn now(&self, period: u32, count: u32, irq_pending: bool) -> u64 {
        let elapsed = self.reset_value - count;
        let mut ticks =
            self.ticks_at_period(period) + (elapsed / self.timer_ticks_per_embassy_tick) as u64;
        if irq_pending && elapsed < self.reset_value / 2 {
            ticks += self.embassy_ticks_per_period as u64;
        }
        ticks
    }
}

/// Embassy time driver, implemented on top of two hardware timers.
pub struct TimerDriver {
    periods: AtomicU32,
    /// Timestamp at which to fire alarm. u64::MAX if no alarm is scheduled.
    alarms: Mutex<AlarmState>,
    queue: Mutex<RefCell<Queue>>,
}

impl TimerDriver {
    #[cfg(feature = "vor1x")]
    #[doc(hidden)]
    pub fn __init<TimekeeperTim: TimInstance, AlarmTim: TimInstance>(
        &self,
        sysclk: Hertz,
        _timekeeper_tim: TimekeeperTim,
        _alarm_tim: AlarmTim,
        timekeeper_irq: va108xx::Interrupt,
        alarm_irq: va108xx::Interrupt,
    ) {
        if ALARM_TIM.get().is_some() || TIMEKEEPER_TIM.get().is_some() {
            return;
        }
        ALARM_TIM.set(AlarmTim::ID).ok();
        TIMEKEEPER_TIM.set(TimekeeperTim::ID).ok();
        enable_peripheral_clock(PeripheralSelect::Irqsel);
        enable_tim_clk(TimekeeperTim::ID);
        assert_tim_reset_for_cycles(TimekeeperTim::ID, 2);

        let mut timekeeper_reg_block = unsafe { TimekeeperTim::ID.steal_regs() };
        let mut alarm_tim_reg_block = unsafe { AlarmTim::ID.steal_regs() };
        let timekeeper_config = TimekeeperConfig::new(sysclk.to_raw());
        timekeeper_reg_block.write_reset_value(timekeeper_config.reset_value);
        // Decrementing counter.
        timekeeper_reg_block.write_count_value(timekeeper_config.reset_value);
        TIMEKEEPER_IRQ.set(timekeeper_irq).ok();
        TIMEKEEPER_CONFIG.set(timekeeper_config).ok();
        let irqsel = unsafe { va108xx::Irqsel::steal() };
        // Switch on. Timekeeping should always be done.
        irqsel
            .tim(TimekeeperTim::ID.value() as usize)
            .write(|w| unsafe { w.bits(timekeeper_irq as u32) });
        unsafe {
            enable_nvic_interrupt(timekeeper_irq);
        }
        timekeeper_reg_block.modify_control(|mut value| {
            value.set_irq_enable(true);
            value
        });
        timekeeper_reg_block.write_enable_control(EnableControl::new_enable());

        enable_tim_clk(AlarmTim::ID);
        assert_tim_reset_for_cycles(AlarmTim::ID, 2);

        // Explicitely disable alarm timer until needed.
        alarm_tim_reg_block.modify_control(|mut value| {
            value.set_irq_enable(false);
            value.set_enable(false);
            value
        });
        // Enable general interrupts. The IRQ enable of the peripheral remains cleared.
        unsafe {
            enable_nvic_interrupt(alarm_irq);
        }
        irqsel
            .tim(AlarmTim::ID.value() as usize)
            .write(|w| unsafe { w.bits(alarm_irq as u32) });
    }

    #[cfg(feature = "vor4x")]
    #[doc(hidden)]
    pub fn __init<TimekeeperTim: TimInstance, AlarmTim: TimInstance>(
        &self,
        _timekeeper_tim: TimekeeperTim,
        _alarm_tim: AlarmTim,
        clocks: &crate::clock::Clocks,
    ) {
        if ALARM_TIM.get().is_some() || TIMEKEEPER_TIM.get().is_some() {
            return;
        }
        ALARM_TIM.set(AlarmTim::ID).ok();
        TIMEKEEPER_TIM.set(TimekeeperTim::ID).ok();
        let mut timekeeper_regs = unsafe { TimekeeperTim::ID.steal_regs() };
        let mut alarm_regs = unsafe { AlarmTim::ID.steal_regs() };

        enable_tim_clk(TimekeeperTim::ID);
        assert_tim_reset_for_cycles(TimekeeperTim::ID, 2);

        let timekeeper_config = TimekeeperConfig::new(TimekeeperTim::clock(clocks).to_raw());
        timekeeper_regs.write_reset_value(timekeeper_config.reset_value);
        // Decrementing counter.
        timekeeper_regs.write_count_value(timekeeper_config.reset_value);
        TIMEKEEPER_IRQ.set(TimekeeperTim::IRQ).ok();
        TIMEKEEPER_CONFIG.set(timekeeper_config).ok();
        // Switch on. Timekeeping should always be done.
        unsafe {
            enable_nvic_interrupt(TimekeeperTim::IRQ);
        }
        timekeeper_regs.modify_control(|mut value| {
            value.set_irq_enable(true);
            value
        });
        timekeeper_regs.write_enable_control(EnableControl::new_enable());

        enable_tim_clk(AlarmTim::ID);
        assert_tim_reset_for_cycles(AlarmTim::ID, 2);
        // Explicitely disable alarm timer until needed.
        alarm_regs.modify_control(|mut value| {
            value.set_irq_enable(false);
            value.set_enable(false);
            value
        });
        // Enable general interrupts. The IRQ enable of the peripheral remains cleared.
        unsafe {
            enable_nvic_interrupt(AlarmTim::IRQ);
        }
    }

    fn timekeeper_tim() -> MmioRegisters<'static> {
        TIMEKEEPER_TIM
            .get()
            .map(|tim| unsafe { tim.steal_regs() })
            .unwrap()
    }
    fn alarm_tim() -> MmioRegisters<'static> {
        ALARM_TIM
            .get()
            .map(|tim| unsafe { tim.steal_regs() })
            .unwrap()
    }

    /// Should be called inside the IRQ of the timekeeper timer.
    ///
    /// The timekeeper IRQ must not be preempted by an interrupt which uses embassy time.
    /// Between IRQ entry and the period increment, [`Driver::now`] can not detect the pending
    /// period and would return a timestamp one period in the past.
    ///
    /// # Safety
    ///
    /// This function has to be called once by the TIM IRQ used for the timekeeping.
    pub unsafe fn on_interrupt_timekeeping(&self) {
        self.next_period();
    }

    /// Should be called inside the IRQ of the alarm timer.
    ///
    /// # Safety
    ///
    /// This function has to be called once by the TIM IRQ used for the alarm handling.
    pub unsafe fn on_interrupt_alarm(&self) {
        critical_section::with(|cs| {
            if self.alarms.borrow(cs).timestamp.get() <= self.now() {
                self.trigger_alarm(cs)
            }
        })
    }

    fn next_period(&self) {
        let period = self.periods.fetch_add(1, Ordering::AcqRel) + 1;
        let timekeeper_config = TIMEKEEPER_CONFIG.get().unwrap();
        let embassy_ticks = timekeeper_config.ticks_at_period(period);
        critical_section::with(|cs| {
            let alarm = &self.alarms.borrow(cs);
            let at = alarm.timestamp.get();
            if at < embassy_ticks {
                self.trigger_alarm(cs);
            } else {
                let mut alarm_tim = Self::alarm_tim();

                let remaining_ticks = (at - embassy_ticks)
                    .checked_mul(timekeeper_config.timer_ticks_per_embassy_tick as u64);
                // Arm the alarm timer once it is in counter range.
                if remaining_ticks.is_some_and(|v| v <= u32::MAX as u64) {
                    alarm_tim.write_enable_control(EnableControl::new_disable());
                    alarm_tim.write_count_value(remaining_ticks.unwrap() as u32);
                    alarm_tim.modify_control(|mut value| {
                        value.set_irq_enable(true);
                        value
                    });
                    alarm_tim.write_enable_control(EnableControl::new_enable());
                }
            }
        })
    }

    fn trigger_alarm(&self, cs: CriticalSection) {
        Self::alarm_tim().modify_control(|mut value| {
            value.set_irq_enable(false);
            value.set_enable(false);
            value
        });

        let alarm = &self.alarms.borrow(cs);
        // Setting the maximum value disables the alarm.
        alarm.timestamp.set(u64::MAX);

        // Call after clearing alarm, so the callback can set another alarm.
        let mut next = self
            .queue
            .borrow(cs)
            .borrow_mut()
            .next_expiration(self.now());
        while !self.set_alarm(cs, next) {
            next = self
                .queue
                .borrow(cs)
                .borrow_mut()
                .next_expiration(self.now());
        }
    }

    fn set_alarm(&self, cs: CriticalSection, timestamp: u64) -> bool {
        let Some(timekeeper_config) = TIMEKEEPER_CONFIG.get() else {
            return false;
        };
        let mut alarm_tim = Self::alarm_tim();
        alarm_tim.modify_control(|mut value| {
            value.set_irq_enable(false);
            value.set_enable(false);
            value
        });

        let alarm = self.alarms.borrow(cs);
        alarm.timestamp.set(timestamp);

        let t = self.now();
        if timestamp <= t {
            alarm.timestamp.set(u64::MAX);
            return false;
        }

        // If it hasn't triggered yet, setup the relevant reset value, regardless of whether
        // the interrupts are enabled or not. When they are enabled at a later point, the
        // right value is already set.

        // If the timestamp is in the next few ticks, add a bit of buffer to be sure the alarm
        // is not missed.
        //
        // This means that an alarm can be delayed for up to 2 ticks (from t+1 to t+3), but this is allowed
        // by the Alarm trait contract. What's not allowed is triggering alarms *before* their scheduled time,
        // and we don't do that here.
        let safe_timestamp = timestamp.max(t + 3);
        let timer_ticks =
            (safe_timestamp - t).checked_mul(timekeeper_config.timer_ticks_per_embassy_tick as u64);
        alarm_tim.write_reset_value(u32::MAX);
        if timer_ticks.is_some_and(|v| v <= u32::MAX as u64) {
            alarm_tim.write_count_value(timer_ticks.unwrap() as u32);
            alarm_tim.modify_control(|mut value| {
                value.set_irq_enable(true);
                value.set_enable(true);
                value
            });
        }
        // If it's too far in the future, don't enable timer yet.
        // It will be enabled later by `next_period`.

        true
    }
}

impl Driver for TimerDriver {
    fn now(&self) -> u64 {
        let (Some(timekeeper_config), Some(&timekeeper_irq)) =
            (TIMEKEEPER_CONFIG.get(), TIMEKEEPER_IRQ.get())
        else {
            return 0;
        };
        loop {
            // Acquire ensures that we get the latest value of `periods` and
            // no instructions can be reordered before the load.
            let period1 = self.periods.load(Ordering::Acquire);
            let count = Self::timekeeper_tim().read_count_value();
            // The double read only catches an IRQ which ran in between. The pending check
            // covers a reload whose IRQ is delayed, for example by a critical section.
            let irq_pending = cortex_m::peripheral::NVIC::is_pending(timekeeper_irq);
            let period2 = self.periods.load(Ordering::Relaxed);
            if period1 == period2 {
                return timekeeper_config.now(period1, count, irq_pending);
            }
        }
    }

    fn schedule_wake(&self, at: u64, waker: &core::task::Waker) {
        critical_section::with(|cs| {
            let mut queue = self.queue.borrow(cs).borrow_mut();

            if queue.schedule_wake(at, waker) {
                let mut next = queue.next_expiration(self.now());
                while !self.set_alarm(cs, next) {
                    next = queue.next_expiration(self.now());
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIMER_CLOCK_HZ: u32 = 50_000_000;

    #[test]
    fn now_without_pending_irq() {
        let config = TimekeeperConfig::new(TIMER_CLOCK_HZ);
        let tpe = config.timer_ticks_per_embassy_tick;
        assert_eq!(config.now(0, config.reset_value, false), 0);
        assert_eq!(
            config.now(3, config.reset_value - 5 * tpe, false),
            config.ticks_at_period(3) + 5
        );
        assert_eq!(config.now(3, 0, false), config.ticks_at_period(4) - 1);
    }

    #[test]
    fn now_adds_period_after_reload_with_pending_irq() {
        let config = TimekeeperConfig::new(TIMER_CLOCK_HZ);
        let before_reload = config.now(3, 0, false);
        let after_reload = config.now(3, config.reset_value, true);
        assert_eq!(after_reload, config.ticks_at_period(4));
        assert!(after_reload > before_reload);
        // Same instant once the IRQ incremented the period.
        assert_eq!(after_reload, config.now(4, config.reset_value, false));
    }

    #[test]
    fn now_ignores_pending_irq_before_reload() {
        let config = TimekeeperConfig::new(TIMER_CLOCK_HZ);
        assert_eq!(config.now(3, 0, true), config.now(3, 0, false));
    }

    #[test]
    fn now_does_not_overflow_at_last_period() {
        let config = TimekeeperConfig::new(TIMER_CLOCK_HZ);
        assert_eq!(
            config.now(u32::MAX, config.reset_value, true),
            config.ticks_at_period(u32::MAX) + config.embassy_ticks_per_period as u64
        );
    }
}
