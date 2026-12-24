// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

//! Option expiration deliveries reported by Interactive Brokers.
//!
//! Hours after an option expires, IB closes the position with an execution flagged by its
//! `optExerciseOrLapseType` (expired, exercised or assigned), without a price or a commission
//! report, and omits the contract from the account's positions. An expired option that IB
//! omits is delivered in the quantity that execution closed. IB serves executions only for the
//! current day, so for a client that sees no such execution, an option that a snapshot after
//! its expiration still held, and that a later snapshot omits, is delivered in the quantity
//! that snapshot held. When both are seen they must agree. Its payout comes from the contract's
//! settlement terms, since the execution carries none:
//!
//! - Physical settlement closes the option at zero: IB books the underlying at the strike in a
//!   separate position update, which carries the option's intrinsic value.
//! - Cash settlement at the close, for an index option whose last trade is at its underlying's
//!   regular session close, pays its intrinsic value against the underlying's close on the
//!   expiration date, from IB's daily bar for the underlying.
//!
//! An option IB lapsed whose terms are neither closes at zero. Any other expired option that
//! the client cannot settle from this evidence stays open, and the client logs an error naming
//! it.

use std::{str::FromStr, sync::Arc, time::Duration};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use ibapi::{
    client::Client,
    contracts::{Contract, ContractDetails},
    market_data::{
        TradingHours,
        historical::{Bar, BarSize, BarTimestamp, Duration as IBDuration, WhatToShow},
    },
};
use indexmap::IndexMap;
use nautilus_common::{
    cache::Cache,
    live::sender::EventSender,
    messages::{
        ExecutionEvent, ExecutionReport,
        execution::{GenerateFillReportsBuilder, GeneratePositionStatusReportsBuilder},
    },
};
use nautilus_core::{UnixNanos, time::get_atomic_clock_realtime};
use nautilus_model::{
    data::InstrumentClose,
    enums::{InstrumentCloseType, OptionKind},
    identifiers::{AccountId, ClientId, InstrumentId, Venue},
    instruments::{InstrumentAny, OptionContract},
    reports::{ExecutionMassStatus, PositionStatusReport, mass_status::OptionDelivery},
    types::Price,
};
use rust_decimal::Decimal;

use super::{parse::OptionExpiration, reports::IbReportClient};
use crate::{
    common::enums::IbSecurityType,
    providers::{
        instruments::InteractiveBrokersInstrumentProvider,
        parse::{expiry_timestring_to_unix_nanos, tick_size_to_precision},
    },
};

const NOT_SEEN_HELD: &str =
    "IB no longer reports it and no snapshot since its expiration showed IB holding it";
const EVIDENCE_DISAGREES: &str = "IB's expiration executions closed a quantity other than the one \
                                  IB first reported holding since its expiration";
const NO_EXECUTIONS: &str = "IB's exercise and lapse executions could not be collected";
const NO_COVERAGE: &str = "IB position reports do not cover the instrument";
const NOT_SETTLED: &str = "IB delivered it but the reported quantity did not settle the position";
const UNKNOWN_SETTLEMENT: &str = "its settlement is unknown for its underlying's security type";
const NO_CONTRACT_DETAILS: &str = "its IB contract details are not loaded";
const OPENING_SETTLEMENT: &str =
    "it settles against an opening print after its last trade date, which IB does not report";
const NO_UNDERLYING: &str = "its IB contract details name no underlying contract";
const NO_EXPIRATION_DATE: &str = "its IB last trade date is not a date";
const NO_REAL_EXPIRATION_DATE: &str = "IB reports no expiration date for it";
const NOT_AT_CLOSE: &str = "IB does not list its underlying's regular session closing at its last \
                            trade, so it may settle on another print";
const CLOSE_NOT_PUBLISHED: &str =
    "IB has not published the underlying's close for the expiration date";
const PAYOUT_NOT_REPRESENTABLE: &str = "its payout cannot be represented as a price";

// Reasons that can clear on a later check, retried at most once per interval; the others are
// final for the session
const RETRIED: [&str; 4] = [
    CLOSE_NOT_PUBLISHED,
    NO_CONTRACT_DETAILS,
    NOT_SEEN_HELD,
    NO_EXECUTIONS,
];
const RETRY_INTERVAL_NS: u64 = 300_000_000_000;

// How long after a delivery is reported an option still open is taken as not settled, leaving
// the engine time to apply it
const SETTLE_GRACE_NS: u64 = 5_000_000_000;

/// Expired options collected from the cache at a timestamp.
pub(super) type ExpiredOptions = (UnixNanos, Vec<OptionContract>);

/// Returns the option contracts held open in the account whose expiration is at or before `now`.
pub(super) fn expired_options(
    cache: &Cache,
    account_id: AccountId,
    now: UnixNanos,
) -> Vec<OptionContract> {
    let mut options = AHashMap::new();

    for position in cache.positions_open_refs(None, None, None, Some(&account_id), None) {
        let instrument_id = position.instrument_id;
        if let Some(InstrumentAny::OptionContract(option)) = cache.instrument(&instrument_id)
            && option.expiration_ns <= now
        {
            options
                .entry(instrument_id)
                .or_insert_with(|| option.clone());
        }
    }

    let mut options: Vec<_> = options.into_values().collect();
    options.sort_unstable_by_key(|option| option.id);
    options
}

/// What an account snapshot shows about an expired option position.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum ExpiredOptionState {
    /// IB delivered `signed_qty` of the option, from its exercise or lapse executions or an
    /// earlier snapshot since its expiration. `lapsed` when IB booked every execution as a lapse.
    Delivered {
        option: Box<OptionContract>,
        signed_qty: Decimal,
        lapsed: bool,
    },
    /// The option cannot settle from IB's reports.
    Unsettled {
        instrument_id: InstrumentId,
        expiration_ns: UnixNanos,
        reason: &'static str,
    },
}

/// Tracks the quantity IB held in expired options across account snapshots.
///
/// Absence from a snapshot is delivery evidence only after a snapshot since expiration held the
/// option: a client that starts after IB omits an option cannot tell a delivery from a position
/// that never reached the account, so the option stays open.
#[derive(Debug, Default)]
pub(super) struct OptionDeliveryTracker {
    held: AHashMap<InstrumentId, Decimal>,
    reported: AHashMap<InstrumentId, UnixNanos>,
    unsettled: AHashMap<InstrumentId, &'static str>,
    retry_at: AHashMap<InstrumentId, UnixNanos>,
    omitted_at: AHashMap<InstrumentId, UnixNanos>,
}

impl OptionDeliveryTracker {
    /// Observes an account snapshot for the expired `options` collected at `ts_collected`, with
    /// what IB's exercise and lapse executions closed of each option, or `None` when they could
    /// not be collected in full.
    ///
    /// Returns each delivered option and each option that cannot settle, the latter once per
    /// reason. An option that cannot settle for a final reason is not observed again, and one
    /// that cannot settle yet is observed again once its retry interval has passed.
    pub(super) fn observe(
        &mut self,
        options: &[OptionContract],
        ts_collected: UnixNanos,
        account_id: AccountId,
        reports: &[PositionStatusReport],
        expirations: Option<&AHashMap<InstrumentId, Executed>>,
        has_coverage: impl Fn(InstrumentId) -> bool,
    ) -> Vec<ExpiredOptionState> {
        let mut states = Vec::new();

        for option in options {
            let instrument_id = option.id;

            if !self.is_due(instrument_id, ts_collected) {
                continue;
            }

            if let Some(&ts_reported) = self.reported.get(&instrument_id) {
                // Options collected after the engine had time to apply the delivery should have
                // settled
                if ts_collected.as_u64() > ts_reported.as_u64() + SETTLE_GRACE_NS {
                    states.extend(self.unsettled(option, NOT_SETTLED, ts_collected));
                }
                continue;
            }

            // The first quantity held since expiration is the one IB's expiration executions
            // close, as a later snapshot may follow only some of them
            let reported_qty = reported_qty(reports, account_id, instrument_id);
            if !reported_qty.is_zero() {
                self.held.entry(instrument_id).or_insert(reported_qty);
                continue;
            }

            if !has_coverage(instrument_id) {
                states.extend(self.unsettled(option, NO_COVERAGE, ts_collected));
                continue;
            }

            // IB's exercise or lapse execution is the delivery itself; a snapshot that held
            // the option is the evidence left once the execution falls out of IB's daily window
            let Some(expirations) = expirations else {
                states.extend(self.unsettled(option, NO_EXECUTIONS, ts_collected));
                continue;
            };
            let executed = expirations.get(&instrument_id).copied();
            let held = self.held.get(&instrument_id).copied();

            match (executed, held) {
                (Some(executed), Some(held)) if executed.signed_qty != held => {
                    states.extend(self.unsettled(option, EVIDENCE_DISAGREES, ts_collected));
                }
                (Some(executed), _) => states.push(ExpiredOptionState::Delivered {
                    option: Box::new(option.clone()),
                    signed_qty: executed.signed_qty,
                    lapsed: executed.lapsed,
                }),
                // The execution tells a lapse from an exercise, so it is waited for an interval
                (None, Some(signed_qty)) => {
                    let omitted_at = *self.omitted_at.entry(instrument_id).or_insert(ts_collected);
                    if ts_collected.as_u64() >= omitted_at.as_u64() + RETRY_INTERVAL_NS {
                        states.push(ExpiredOptionState::Delivered {
                            option: Box::new(option.clone()),
                            signed_qty,
                            lapsed: false,
                        });
                    }
                }
                (None, None) => {
                    states.extend(self.unsettled(option, NOT_SEEN_HELD, ts_collected));
                }
            }
        }

        let open: AHashSet<_> = options.iter().map(|option| option.id).collect();
        self.held
            .retain(|instrument_id, _| open.contains(instrument_id));
        self.reported
            .retain(|instrument_id, _| open.contains(instrument_id));
        self.unsettled
            .retain(|instrument_id, _| open.contains(instrument_id));
        self.retry_at
            .retain(|instrument_id, _| open.contains(instrument_id));
        self.omitted_at
            .retain(|instrument_id, _| open.contains(instrument_id));

        states
    }

    /// Returns whether a check at `now` could settle `instrument_id` from a delivery IB has not
    /// yet reported: it was not reported for settlement, nor left open for a final reason, and
    /// any retry interval has passed.
    pub(super) fn awaits_delivery(&self, instrument_id: InstrumentId, now: UnixNanos) -> bool {
        !self.reported.contains_key(&instrument_id) && self.is_due(instrument_id, now)
    }

    // Returns whether `instrument_id` is to be observed at `now`
    fn is_due(&self, instrument_id: InstrumentId, now: UnixNanos) -> bool {
        match self.unsettled.get(&instrument_id) {
            None => true,
            Some(reason) if RETRIED.contains(reason) => self
                .retry_at
                .get(&instrument_id)
                .is_none_or(|retry_at| now >= *retry_at),
            Some(_) => false,
        }
    }

    /// Records that the delivery of `instrument_id` was reported for settlement at `ts_reported`.
    pub(super) fn mark_reported(&mut self, instrument_id: InstrumentId, ts_reported: UnixNanos) {
        self.held.remove(&instrument_id);
        self.reported.insert(instrument_id, ts_reported);
    }

    /// Flags `option` as unsettled for `reason` at `ts_flagged`, and returns its unsettled state
    /// the first time it is flagged for that reason.
    pub(super) fn unsettled(
        &mut self,
        option: &OptionContract,
        reason: &'static str,
        ts_flagged: UnixNanos,
    ) -> Option<ExpiredOptionState> {
        if RETRIED.contains(&reason) {
            self.retry_at.insert(
                option.id,
                UnixNanos::from(ts_flagged.as_u64() + RETRY_INTERVAL_NS),
            );
        }

        (self.unsettled.insert(option.id, reason) != Some(reason)).then_some(
            ExpiredOptionState::Unsettled {
                instrument_id: option.id,
                expiration_ns: option.expiration_ns,
                reason,
            },
        )
    }
}

/// What an option's exercise and lapse executions closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Executed {
    /// The quantity closed: positive for a long option.
    pub(super) signed_qty: Decimal,
    /// Whether IB booked every execution as a lapse or expiration.
    pub(super) lapsed: bool,
}

/// Returns the executions booked at or after their option's expiration: an exercise or assignment
/// before it closed the option as a fill.
fn at_expiration(
    options: &[OptionContract],
    expirations: Vec<OptionExpiration>,
) -> Vec<OptionExpiration> {
    let expiration_ns: AHashMap<_, _> = options
        .iter()
        .map(|option| (option.id, option.expiration_ns))
        .collect();

    expirations
        .into_iter()
        .filter(|expiration| {
            expiration_ns
                .get(&expiration.instrument_id)
                .is_some_and(|expiration_ns| expiration.ts_event >= *expiration_ns)
        })
        .collect()
}

/// Returns what each option's exercise and lapse executions closed.
///
/// IB corrects an execution with one whose ID differs only after the final period, so only the
/// latest of each is counted.
fn expiration_quantities(expirations: Vec<OptionExpiration>) -> AHashMap<InstrumentId, Executed> {
    let mut latest: AHashMap<(InstrumentId, String), (u32, OptionExpiration)> = AHashMap::new();

    for expiration in expirations {
        let (base, revision) = match expiration.execution_id.rsplit_once('.') {
            Some((base, suffix)) => (base.to_string(), suffix.parse().unwrap_or(0)),
            None => (expiration.execution_id.clone(), 0),
        };
        let key = (expiration.instrument_id, base);
        match latest.get(&key) {
            Some((current, _)) if *current >= revision => {}
            _ => {
                latest.insert(key, (revision, expiration));
            }
        }
    }

    let mut executed: AHashMap<InstrumentId, Executed> = AHashMap::new();

    for (_, expiration) in latest.into_values() {
        let entry = executed
            .entry(expiration.instrument_id)
            .or_insert(Executed {
                signed_qty: Decimal::ZERO,
                lapsed: true,
            });
        entry.signed_qty += expiration.signed_qty;
        entry.lapsed &= expiration.lapsed;
    }
    executed
}

/// Returns the signed quantity of `instrument_id` the position reports hold for `account_id`.
fn reported_qty(
    reports: &[PositionStatusReport],
    account_id: AccountId,
    instrument_id: InstrumentId,
) -> Decimal {
    reports
        .iter()
        .filter(|report| report.account_id == account_id && report.instrument_id == instrument_id)
        .map(|report| report.signed_decimal_qty)
        .sum()
}

/// How an expired option's payout is determined.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettlementTerms {
    /// The option closes at zero, and IB delivers the underlying stock or future at the strike.
    Physical,
    /// The option pays its intrinsic value against the underlying's close on `date`.
    CashAtClose {
        underlying_contract_id: i32,
        date: time::Date,
    },
}

/// Returns the settlement terms of an option from its IB contract details, or why it cannot be
/// settled.
///
/// An option on a stock, an ETF or a future delivers its underlying, and an option on an index
/// pays cash.
pub(super) fn settlement_terms(
    details: Option<&ContractDetails>,
) -> Result<SettlementTerms, &'static str> {
    let details = details.ok_or(NO_CONTRACT_DETAILS)?;

    match IbSecurityType::from_str(&details.under_security_type) {
        Ok(IbSecurityType::Stock | IbSecurityType::Future) => Ok(SettlementTerms::Physical),
        Ok(IbSecurityType::Index) => {
            let last_trade = details
                .contract
                .last_trade_date_or_contract_month
                .get(..8)
                .unwrap_or_default();

            if details.real_expiration_date.is_empty() {
                return Err(NO_REAL_EXPIRATION_DATE);
            }

            if details.real_expiration_date != last_trade {
                return Err(OPENING_SETTLEMENT);
            }

            if details.under_contract_id <= 0 {
                return Err(NO_UNDERLYING);
            }

            let date = parse_ib_date(last_trade).ok_or(NO_EXPIRATION_DATE)?;
            Ok(SettlementTerms::CashAtClose {
                underlying_contract_id: details.under_contract_id,
                date,
            })
        }
        _ => Err(UNKNOWN_SETTLEMENT),
    }
}

fn parse_ib_date(value: &str) -> Option<time::Date> {
    if value.len() != 8 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }

    let year = value[..4].parse().ok()?;
    let month = time::Month::try_from(value[4..6].parse::<u8>().ok()?).ok()?;
    let day = value[6..].parse().ok()?;
    time::Date::from_calendar_date(year, month, day).ok()
}

/// Returns the payout per unit of `option` on `terms`, given the underlying's close for a
/// cash-settled option.
pub(super) fn settlement_payout(
    option: &OptionContract,
    terms: SettlementTerms,
    underlying_close: Option<Price>,
) -> Result<Price, &'static str> {
    match terms {
        SettlementTerms::Physical => Ok(Price::zero(option.price_precision)),
        SettlementTerms::CashAtClose { .. } => {
            let close = underlying_close.ok_or(CLOSE_NOT_PUBLISHED)?;
            cash_payout(option, close).map_err(|e| {
                tracing::warn!("Failed to compute the payout for {}: {e}", option.id);
                PAYOUT_NOT_REPRESENTABLE
            })
        }
    }
}

/// Returns the payout of `option` given the `payout` its settlement terms gave, falling back to
/// zero for an option IB lapsed whose terms do not determine one, as when its lapse execution
/// closes it as a fill. A close IB has yet to publish is waited for.
pub(super) fn lapsed_payout(
    option: &OptionContract,
    lapsed: bool,
    payout: Result<Price, &'static str>,
) -> Result<Price, &'static str> {
    match payout {
        Err(reason) if lapsed && reason != CLOSE_NOT_PUBLISHED => {
            Ok(Price::zero(option.price_precision))
        }
        payout => payout,
    }
}

/// Returns the instant the regular session listed in `details` closes on `date`, if IB lists
/// one.
pub(super) fn regular_session_close(
    details: &ContractDetails,
    date: time::Date,
) -> Option<UnixNanos> {
    let date = format!(
        "{:04}{:02}{:02}",
        date.year(),
        u8::from(date.month()),
        date.day()
    );
    let close = details
        .liquid_hours
        .iter()
        .filter_map(|session| session.split_once('-'))
        .filter_map(|(_, end)| end.split_once(':'))
        .filter(|(end_date, _)| *end_date == date)
        .map(|(_, time)| time)
        .next_back()?;

    if close.len() != 4 || !close.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }

    expiry_timestring_to_unix_nanos(
        &format!("{date} {}:{}:00", &close[..2], &close[2..]),
        Some(details),
    )
    .ok()
}

/// The underlying of a cash-settled option on its expiration date.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct UnderlyingClose {
    /// When its regular session closed, if IB lists it.
    session_close: Option<UnixNanos>,
    /// Its close, if IB published one.
    close: Option<Price>,
}

/// Returns the payout of an `option` settled at its underlying's close.
///
/// Settlement at the close is established only for an option whose last trade is at its
/// underlying's regular session close: one that stops trading earlier may settle on another
/// print, such as an opening or intraday auction.
pub(super) fn close_payout(
    option: &OptionContract,
    terms: SettlementTerms,
    underlying: UnderlyingClose,
) -> Result<Price, &'static str> {
    if underlying.session_close != Some(option.expiration_ns) {
        return Err(NOT_AT_CLOSE);
    }
    settlement_payout(option, terms, underlying.close)
}

/// Returns the intrinsic value of `option` against the underlying's `close`.
///
/// # Errors
///
/// Returns an error if the value cannot be represented as a price.
pub(super) fn cash_payout(option: &OptionContract, close: Price) -> anyhow::Result<Price> {
    let strike = option.strike_price;
    let intrinsic = match option.option_kind {
        OptionKind::Call => close.as_decimal() - strike.as_decimal(),
        OptionKind::Put => strike.as_decimal() - close.as_decimal(),
    };

    Ok(Price::from_decimal_dp(
        intrinsic.max(Decimal::ZERO),
        strike.precision.max(close.precision),
    )?)
}

/// Returns the close of the daily bar for `date`, if IB reported one.
///
/// # Errors
///
/// Returns an error if the close is not a valid price.
pub(super) fn daily_close(
    bars: &[Bar],
    date: time::Date,
    precision: u8,
) -> anyhow::Result<Option<Price>> {
    bars.iter()
        .find(|bar| bar.date == BarTimestamp::Date(date))
        .map(|bar| Ok(Price::new_checked(bar.close, precision)?))
        .transpose()
}

/// Requests the underlying's regular session hours from its IB contract details, and its close
/// on `date` from IB's daily trade bars.
async fn underlying_close(
    client: &Client,
    underlying_contract_id: i32,
    date: time::Date,
    timeout: Duration,
) -> anyhow::Result<UnderlyingClose> {
    let request = Contract {
        contract_id: underlying_contract_id,
        ..Default::default()
    };
    let details = tokio::time::timeout(timeout, client.contract_details(&request))
        .await
        .context("Timeout requesting underlying contract details")??
        .into_iter()
        .next()
        .with_context(|| {
            format!("No contract details for IB contract ID {underlying_contract_id}")
        })?;

    let data = tokio::time::timeout(
        timeout,
        client
            .historical_data(&details.contract, BarSize::Day)
            .duration(IBDuration::days(5))
            .what_to_show(WhatToShow::Trades)
            .trading_hours(TradingHours::Regular)
            .fetch(),
    )
    .await
    .context("Timeout requesting underlying daily bars")??;

    Ok(UnderlyingClose {
        session_close: regular_session_close(&details, date),
        close: daily_close(&data.bars, date, tick_size_to_precision(details.min_tick))?,
    })
}

/// Reports the deliveries of expired options from account snapshots.
pub(super) struct OptionDeliveryReporter {
    client: Arc<Client>,
    report_client: IbReportClient,
    instrument_provider: Arc<InteractiveBrokersInstrumentProvider>,
    client_id: ClientId,
    account_id: AccountId,
    request_timeout: Duration,
    tracker: OptionDeliveryTracker,
}

impl OptionDeliveryReporter {
    pub(super) fn new(
        client: Arc<Client>,
        report_client: IbReportClient,
        instrument_provider: Arc<InteractiveBrokersInstrumentProvider>,
        client_id: ClientId,
        account_id: AccountId,
        request_timeout: Duration,
    ) -> Self {
        Self {
            client,
            report_client,
            instrument_provider,
            client_id,
            account_id,
            request_timeout,
            tracker: OptionDeliveryTracker::default(),
        }
    }

    /// Reports the deliveries found for each batch of expired options until the sender closes.
    pub(super) async fn run(
        mut self,
        mut receiver: tokio::sync::mpsc::Receiver<ExpiredOptions>,
        exec_sender: EventSender<ExecutionEvent>,
    ) {
        while let Some((ts_collected, options)) = receiver.recv().await {
            for status in self.collect(ts_collected, &options).await {
                let report = ExecutionReport::MassStatus(Box::new(status));
                if exec_sender.send(ExecutionEvent::Report(report)).is_err() {
                    tracing::warn!("Failed to send IB option delivery");
                }
            }
        }
    }

    async fn collect(
        &mut self,
        ts_collected: UnixNanos,
        options: &[OptionContract],
    ) -> Vec<ExecutionMassStatus> {
        let ts_init = get_atomic_clock_realtime().get_time_ns();
        let command = match GeneratePositionStatusReportsBuilder::default()
            .ts_init(ts_init)
            .build()
        {
            Ok(command) => command,
            Err(e) => {
                tracing::warn!("Failed to build IB option delivery position request: {e}");
                return Vec::new();
            }
        };

        let reports = match self
            .report_client
            .generate_position_status_reports(&command)
            .await
        {
            Ok(reports) => reports,
            Err(e) => {
                tracing::warn!("Failed to request IB positions for expired options: {e:#}");
                return Vec::new();
            }
        };

        // IB books the exercise or lapse execution when it omits the option
        let any_omitted = options.iter().any(|option| {
            self.tracker.awaits_delivery(option.id, ts_collected)
                && reported_qty(&reports, self.account_id, option.id).is_zero()
        });
        let expirations = if any_omitted {
            self.option_expirations(options, ts_init).await
        } else {
            Some(AHashMap::new())
        };
        let provider = Arc::clone(&self.instrument_provider);
        let states = self.tracker.observe(
            options,
            ts_collected,
            self.account_id,
            &reports,
            expirations.as_ref(),
            |instrument_id| provider.has_position_report_coverage(instrument_id),
        );

        let mut deliveries: IndexMap<Venue, Vec<OptionDelivery>> = IndexMap::new();
        let mut delivered = Vec::new();
        let mut underlying_closes = AHashMap::new();

        for state in states {
            let (option, signed_qty, lapsed) = match state {
                ExpiredOptionState::Delivered {
                    option,
                    signed_qty,
                    lapsed,
                } => (option, signed_qty, lapsed),
                unsettled => {
                    log_unsettled(&unsettled);
                    continue;
                }
            };

            let payout = self.payout(&option, &mut underlying_closes).await;
            let payout = match lapsed_payout(&option, lapsed, payout) {
                Ok(payout) => payout,
                Err(reason) => {
                    if let Some(state) = self.tracker.unsettled(&option, reason, ts_collected) {
                        log_unsettled(&state);
                    }
                    continue;
                }
            };

            let close = InstrumentClose::new(
                option.id,
                payout,
                InstrumentCloseType::ContractExpired,
                option.expiration_ns,
                ts_init,
            );
            delivered.push(option.id);
            deliveries
                .entry(option.id.venue)
                .or_default()
                .push(OptionDelivery { close, signed_qty });
        }

        // Stamped after IB's requests, as the engine settles the delivery only once it is sent
        let ts_reported = get_atomic_clock_realtime().get_time_ns();
        for instrument_id in delivered {
            self.tracker.mark_reported(instrument_id, ts_reported);
        }

        deliveries
            .into_iter()
            .map(|(venue, deliveries)| {
                let mut status =
                    ExecutionMassStatus::new(self.client_id, self.account_id, venue, ts_init, None);
                status.set_option_deliveries(deliveries);
                status
            })
            .collect()
    }

    /// Returns what the exercise and lapse executions in IB's current daily window closed of each
    /// option, or `None` if the executions cannot be collected in full.
    async fn option_expirations(
        &self,
        options: &[OptionContract],
        ts_init: UnixNanos,
    ) -> Option<AHashMap<InstrumentId, Executed>> {
        let command = match GenerateFillReportsBuilder::default()
            .ts_init(ts_init)
            .build()
        {
            Ok(command) => command,
            Err(e) => {
                tracing::warn!("Failed to build IB option expiration execution request: {e}");
                return None;
            }
        };

        match self.report_client.generate_fill_evidence(command).await {
            Ok(evidence) if evidence.missing_all => {
                tracing::warn!("IB option expiration executions were not collected in full");
                None
            }
            Ok(evidence) => Some(expiration_quantities(at_expiration(
                options,
                evidence.option_expirations,
            ))),
            Err(e) => {
                tracing::warn!("Failed to request IB option expiration executions: {e:#}");
                None
            }
        }
    }

    // Requests each underlying's close once per check, as IB paces identical requests
    async fn payout(
        &self,
        option: &OptionContract,
        underlying_closes: &mut AHashMap<(i32, time::Date), Option<UnderlyingClose>>,
    ) -> Result<Price, &'static str> {
        let details = self.contract_details(option.id).await;
        let terms = settlement_terms(details.as_ref())?;
        let SettlementTerms::CashAtClose {
            underlying_contract_id,
            date,
        } = terms
        else {
            return settlement_payout(option, terms, None);
        };

        let key = (underlying_contract_id, date);
        if !underlying_closes.contains_key(&key) {
            let underlying = underlying_close(
                &self.client,
                underlying_contract_id,
                date,
                self.request_timeout,
            )
            .await
            .inspect_err(|e| {
                tracing::warn!(
                    "Failed to request the underlying close for {}: {e:#}",
                    option.id
                );
            })
            .ok();
            underlying_closes.insert(key, underlying);
        }

        match underlying_closes.get(&key).copied().flatten() {
            Some(underlying) => close_payout(option, terms, underlying),
            None => Err(CLOSE_NOT_PUBLISHED),
        }
    }

    async fn contract_details(&self, instrument_id: InstrumentId) -> Option<ContractDetails> {
        if let Some(details) = self
            .instrument_provider
            .instrument_id_to_ib_contract_details(&instrument_id)
        {
            return Some(details);
        }

        if let Err(e) = self
            .instrument_provider
            .fetch_contract_details(&self.client, instrument_id, false, None)
            .await
        {
            tracing::warn!("Failed to load IB contract details for {instrument_id}: {e:#}");
        }

        self.instrument_provider
            .instrument_id_to_ib_contract_details(&instrument_id)
    }
}

fn log_unsettled(state: &ExpiredOptionState) {
    if let ExpiredOptionState::Unsettled {
        instrument_id,
        expiration_ns,
        reason,
    } = state
    {
        tracing::error!(
            "Expired option {instrument_id} (expiration {}) left open: {reason}",
            expiration_ns.to_rfc3339(),
        );
    }
}

#[cfg(test)]
mod tests {
    use ibapi::contracts::{
        Currency as IBCurrency, Exchange, OptionRight, SecurityType, Symbol as IBSymbol,
    };
    use nautilus_model::{
        enums::{OmsType, OrderSide, OrderType, PositionSide},
        instruments::Instrument,
        orders::{builder::OrderTestBuilder, stubs::OrderFilledTestBuilder},
        position::Position,
        types::Quantity,
    };
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::providers::parse::parse_ib_contract_to_instrument;

    const ACCOUNT: &str = "IB-001";

    // Expiration fields as IB reported them for the September 2026 weeklies
    fn details(
        local_symbol: &str,
        under_security_type: &str,
        (last_trade_date, last_trade_time): (&str, &str),
        real_expiration_date: &str,
        time_zone_id: &str,
    ) -> ContractDetails {
        let under_symbol = local_symbol.split_whitespace().next().unwrap();
        let right = if local_symbol.as_bytes()[12] == b'P' {
            OptionRight::Put
        } else {
            OptionRight::Call
        };
        let strike = local_symbol[13..].parse::<f64>().unwrap() / 1000.0;

        ContractDetails {
            contract: Contract {
                contract_id: 800_001,
                symbol: IBSymbol::from(under_symbol),
                security_type: SecurityType::Option,
                exchange: Exchange::from("SMART"),
                currency: IBCurrency::from("USD"),
                local_symbol: local_symbol.to_string(),
                last_trade_date_or_contract_month: last_trade_date.to_string(),
                right: Some(right),
                strike,
                multiplier: String::from("100"),
                ..Default::default()
            },
            min_tick: 0.05,
            under_contract_id: 416_904,
            under_symbol: under_symbol.to_string(),
            under_security_type: under_security_type.to_string(),
            time_zone_id: time_zone_id.to_string(),
            last_trade_time: last_trade_time.to_string(),
            real_expiration_date: real_expiration_date.to_string(),
            ..Default::default()
        }
    }

    fn spxw_put() -> ContractDetails {
        details(
            "SPXW  260908P06500000",
            "IND",
            ("20260908", "15:00:00"),
            "20260908",
            "US/Central",
        )
    }

    fn vixw_call() -> ContractDetails {
        details(
            "VIXW  260909C00026000",
            "IND",
            ("20260908", "15:15:00"),
            "20260909",
            "US/Central",
        )
    }

    fn tlt_call() -> ContractDetails {
        details(
            "TLT   260911C00078500",
            "STK",
            ("20260911", "16:15:00"),
            "20260911",
            "US/Eastern",
        )
    }

    fn option(details: &ContractDetails) -> OptionContract {
        let instrument_id =
            InstrumentId::from(format!("{}.XCBO", details.contract.local_symbol).as_str());
        match parse_ib_contract_to_instrument(details, instrument_id).unwrap() {
            InstrumentAny::OptionContract(option) => option,
            other => panic!("expected an option contract, was {other:?}"),
        }
    }

    fn cache_with_short_option(option: &OptionContract) -> Cache {
        let instrument = InstrumentAny::OptionContract(option.clone());
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Sell)
            .quantity(Quantity::from(10))
            .build();
        let filled = OrderFilledTestBuilder::new(&order, &instrument)
            .account_id(AccountId::from(ACCOUNT))
            .last_px(Price::from("2.50"))
            .build();
        let position = Position::new(&instrument, filled.into());

        let mut cache = Cache::default();
        cache.add_instrument(instrument).unwrap();
        cache.add_position(&position, OmsType::Netting).unwrap();
        cache
    }

    fn short_report(option: &OptionContract, qty: &str) -> PositionStatusReport {
        let side = if qty == "0" {
            PositionSide::Flat
        } else {
            PositionSide::Short
        };
        PositionStatusReport::new(
            AccountId::from(ACCOUNT),
            option.id,
            side,
            Quantity::from(qty),
            option.expiration_ns,
            option.expiration_ns,
            None,
            None,
            None,
        )
    }

    fn after(option: &OptionContract, nanos: u64) -> UnixNanos {
        UnixNanos::from(option.expiration_ns.as_u64() + nanos)
    }

    fn observe(
        tracker: &mut OptionDeliveryTracker,
        option: &OptionContract,
        reports: &[PositionStatusReport],
        ts_collected: UnixNanos,
    ) -> Vec<ExpiredOptionState> {
        tracker.observe(
            std::slice::from_ref(option),
            ts_collected,
            AccountId::from(ACCOUNT),
            reports,
            Some(&AHashMap::new()),
            |_| true,
        )
    }

    fn executed(signed_qty: Decimal, lapsed: bool) -> Executed {
        Executed { signed_qty, lapsed }
    }

    // SPX's regular session as IB lists it in the index's contract details
    fn spx_index() -> ContractDetails {
        ContractDetails {
            time_zone_id: String::from("US/Central"),
            liquid_hours: vec![
                String::from("20260908:0830-20260908:1500"),
                String::from("20260909:CLOSED"),
            ],
            ..Default::default()
        }
    }

    fn unsettled(option: &OptionContract, reason: &'static str) -> ExpiredOptionState {
        ExpiredOptionState::Unsettled {
            instrument_id: option.id,
            expiration_ns: option.expiration_ns,
            reason,
        }
    }

    #[rstest]
    fn test_expired_options_selects_open_options_at_or_after_expiration() {
        let option = option(&spxw_put());
        let cache = cache_with_short_option(&option);
        let account_id = AccountId::from(ACCOUNT);

        let before = expired_options(
            &cache,
            account_id,
            UnixNanos::from(option.expiration_ns.as_u64() - 1),
        );
        let at = expired_options(&cache, account_id, option.expiration_ns);
        let other_account = expired_options(&cache, AccountId::from("IB-002"), after(&option, 1));

        assert!(before.is_empty());
        assert_eq!(at, vec![option]);
        assert!(other_account.is_empty());
    }

    #[rstest]
    #[case::omitted(vec![])]
    #[case::reported_flat(vec!["0"])]
    fn test_option_held_after_expiration_then_omitted_is_delivered(
        #[case] later_quantities: Vec<&str>,
    ) {
        let option = option(&spxw_put());
        let mut tracker = OptionDeliveryTracker::default();
        let later: Vec<_> = later_quantities
            .iter()
            .map(|qty| short_report(&option, qty))
            .collect();

        let held = observe(
            &mut tracker,
            &option,
            &[short_report(&option, "10")],
            after(&option, 1),
        );
        let omitted = observe(&mut tracker, &option, &later, after(&option, 2));
        let delivered = observe(
            &mut tracker,
            &option,
            &later,
            after(&option, 2 + RETRY_INTERVAL_NS),
        );

        assert!(held.is_empty());
        assert!(omitted.is_empty());
        assert_eq!(
            delivered,
            vec![ExpiredOptionState::Delivered {
                option: Box::new(option),
                signed_qty: dec!(-10),
                lapsed: false,
            }],
        );
    }

    // An option no snapshot held stays open with one error, and is checked again once the retry
    // interval has passed, as IB may book its execution later
    #[rstest]
    fn test_option_absent_since_start_stays_open_until_its_execution() {
        let option = option(&spxw_put());
        let mut tracker = OptionDeliveryTracker::default();
        let expirations = AHashMap::from([(option.id, executed(dec!(-10), false))]);
        let observe_executed = |tracker: &mut OptionDeliveryTracker, ts_collected| {
            tracker.observe(
                std::slice::from_ref(&option),
                ts_collected,
                AccountId::from(ACCOUNT),
                &[],
                Some(&expirations),
                |_| true,
            )
        };

        let first = observe(&mut tracker, &option, &[], after(&option, 1));
        let second = observe(&mut tracker, &option, &[], after(&option, 2));
        let within_interval = observe_executed(&mut tracker, after(&option, RETRY_INTERVAL_NS));
        let after_interval = observe_executed(&mut tracker, after(&option, RETRY_INTERVAL_NS + 1));

        assert_eq!(first, vec![unsettled(&option, NOT_SEEN_HELD)]);
        assert!(second.is_empty());
        assert!(within_interval.is_empty());
        assert_eq!(
            after_interval,
            vec![ExpiredOptionState::Delivered {
                option: Box::new(option.clone()),
                signed_qty: dec!(-10),
                lapsed: false,
            }],
        );
    }

    #[rstest]
    fn test_option_ib_still_holds_is_not_delivered() {
        let option = option(&spxw_put());
        let mut tracker = OptionDeliveryTracker::default();
        let reports = [short_report(&option, "10")];

        observe(&mut tracker, &option, &reports, after(&option, 1));
        let states = observe(&mut tracker, &option, &reports, after(&option, 2));

        assert!(states.is_empty());
    }

    #[rstest]
    fn test_option_without_position_coverage_stays_open() {
        let option = option(&spxw_put());
        let mut tracker = OptionDeliveryTracker::default();
        observe(
            &mut tracker,
            &option,
            &[short_report(&option, "10")],
            after(&option, 1),
        );

        let states = tracker.observe(
            std::slice::from_ref(&option),
            after(&option, 2),
            AccountId::from(ACCOUNT),
            &[],
            Some(&AHashMap::new()),
            |_| false,
        );

        assert_eq!(states, vec![unsettled(&option, NO_COVERAGE)]);
    }

    // IB's expiration execution settles an option no earlier snapshot saw held, and its
    // quantity is the one delivered
    #[rstest]
    #[case::absent_since_start(None)]
    #[case::held_earlier(Some("3"))]
    fn test_option_with_expiration_execution_is_delivered_in_its_quantity(
        #[case] held: Option<&str>,
    ) {
        let option = option(&spxw_put());
        let mut tracker = OptionDeliveryTracker::default();

        if let Some(qty) = held {
            observe(
                &mut tracker,
                &option,
                &[short_report(&option, qty)],
                after(&option, 1),
            );
        }
        let expirations = AHashMap::from([(option.id, executed(dec!(-3), false))]);

        let states = tracker.observe(
            std::slice::from_ref(&option),
            after(&option, 2),
            AccountId::from(ACCOUNT),
            &[],
            Some(&expirations),
            |_| true,
        );

        assert_eq!(
            states,
            vec![ExpiredOptionState::Delivered {
                option: Box::new(option),
                signed_qty: dec!(-3),
                lapsed: false,
            }],
        );
    }

    #[rstest]
    fn test_lapsed_execution_is_delivered_as_lapsed() {
        let option = option(&spxw_put());
        let mut tracker = OptionDeliveryTracker::default();
        let expirations = AHashMap::from([(option.id, executed(dec!(-3), true))]);

        let states = tracker.observe(
            std::slice::from_ref(&option),
            after(&option, 1),
            AccountId::from(ACCOUNT),
            &[],
            Some(&expirations),
            |_| true,
        );

        assert_eq!(
            states,
            vec![ExpiredOptionState::Delivered {
                option: Box::new(option),
                signed_qty: dec!(-3),
                lapsed: true,
            }],
        );
    }

    // Without the executions, which tell a lapse from an exercise, an option stays open with one
    // error and is checked again after the retry interval, whether or not a snapshot held it
    #[rstest]
    #[case::held(true)]
    #[case::not_held(false)]
    fn test_option_without_collected_executions(#[case] held: bool) {
        let option = option(&spxw_put());
        let mut tracker = OptionDeliveryTracker::default();

        if held {
            observe(
                &mut tracker,
                &option,
                &[short_report(&option, "10")],
                after(&option, 1),
            );
        }

        let states = tracker.observe(
            std::slice::from_ref(&option),
            after(&option, 2),
            AccountId::from(ACCOUNT),
            &[],
            None,
            |_| true,
        );

        assert_eq!(states, vec![unsettled(&option, NO_EXECUTIONS)]);
        assert!(!tracker.awaits_delivery(option.id, after(&option, 3)));
        assert!(tracker.awaits_delivery(option.id, after(&option, 2 + RETRY_INTERVAL_NS)));
    }

    // An option left open for a final reason is not observed again, so it requests nothing
    // more; one waiting on IB is observed again once the retry interval has passed
    #[rstest]
    #[case::final_reason(UNKNOWN_SETTLEMENT, false)]
    #[case::close_not_published(CLOSE_NOT_PUBLISHED, true)]
    #[case::no_contract_details(NO_CONTRACT_DETAILS, true)]
    fn test_option_left_open_awaits_delivery_only_for_a_retried_reason(
        #[case] reason: &'static str,
        #[case] expected_retried: bool,
    ) {
        let option = option(&spxw_put());
        let mut tracker = OptionDeliveryTracker::default();
        observe(
            &mut tracker,
            &option,
            &[short_report(&option, "10")],
            after(&option, 1),
        );
        observe(&mut tracker, &option, &[], after(&option, 2));
        let flagged = after(&option, 2);
        let retry = UnixNanos::from(flagged.as_u64() + RETRY_INTERVAL_NS);

        let first = tracker.unsettled(&option, reason, flagged);
        let again = tracker.unsettled(&option, reason, flagged);
        let within_interval = observe(
            &mut tracker,
            &option,
            &[],
            UnixNanos::from(retry.as_u64() - 1),
        );
        let after_interval = observe(&mut tracker, &option, &[], retry);

        assert_eq!(first, Some(unsettled(&option, reason)));
        assert_eq!(again, None);
        assert!(!tracker.awaits_delivery(option.id, UnixNanos::from(retry.as_u64() - 1)));
        assert!(within_interval.is_empty());
        assert_eq!(!after_interval.is_empty(), expected_retried);
    }

    // An option still held is not flagged for missing position coverage
    #[rstest]
    fn test_option_held_without_position_coverage_is_not_flagged() {
        let option = option(&spxw_put());
        let mut tracker = OptionDeliveryTracker::default();

        let states = tracker.observe(
            std::slice::from_ref(&option),
            after(&option, 1),
            AccountId::from(ACCOUNT),
            &[short_report(&option, "10")],
            Some(&AHashMap::new()),
            |_| false,
        );

        assert!(states.is_empty());
    }

    // Evidence that disagrees on the quantity settles nothing: the option stays open with one error
    #[rstest]
    fn test_option_whose_execution_and_snapshot_disagree_stays_open() {
        let option = option(&spxw_put());
        let mut tracker = OptionDeliveryTracker::default();
        observe(
            &mut tracker,
            &option,
            &[short_report(&option, "10")],
            after(&option, 1),
        );
        let expirations = AHashMap::from([(option.id, executed(dec!(-3), false))]);
        let mut observe_omitted = |ts_collected| {
            tracker.observe(
                std::slice::from_ref(&option),
                ts_collected,
                AccountId::from(ACCOUNT),
                &[],
                Some(&expirations),
                |_| true,
            )
        };

        let first = observe_omitted(after(&option, 2));
        let second = observe_omitted(after(&option, 3));

        assert_eq!(first, vec![unsettled(&option, EVIDENCE_DISAGREES)]);
        assert!(second.is_empty());
    }

    // A corrected execution replaces the one it corrects; separate executions add up, and an
    // option lapsed only when every counted execution is a lapse
    #[rstest]
    fn test_expiration_quantities_count_only_the_latest_correction() {
        let put = InstrumentId::from("SPXW  261224P07160000.XCBO");
        let call = InstrumentId::from("SPXW  261224C07235000.XCBO");
        let expiration = |execution_id: &str, instrument_id, signed_qty, lapsed| OptionExpiration {
            execution_id: execution_id.to_string(),
            instrument_id,
            signed_qty,
            ts_event: UnixNanos::default(),
            lapsed,
        };

        let quantities = expiration_quantities(vec![
            expiration("0002b331.6b2cb5e6.01.02", put, dec!(3), true),
            expiration("0002b331.6b2cb5e6.01.01", put, dec!(2), false),
            expiration("0002b331.6b2cb5e7.01.01", call, dec!(-1), true),
            expiration("0002b331.6b2cb5e7.01.02", put, dec!(1), true),
            expiration("0002b331.6b2cb5e8.01.01", call, dec!(-5), true),
            expiration("0002b331.6b2cb5e8.01.02", call, dec!(-2), false),
        ]);

        assert_eq!(
            quantities,
            AHashMap::from([
                (put, executed(dec!(4), true)),
                (call, executed(dec!(-3), false)),
            ])
        );
    }

    // An exercise or assignment before expiration closed the option as a fill, so only the
    // executions at or after its expiration are delivery evidence
    #[rstest]
    fn test_at_expiration_drops_executions_before_the_expiration() {
        let spxw = option(&spxw_put());
        let other = InstrumentId::from("SPXW  260908C06600000.XCBO");
        let expiration = |instrument_id, ts_event| OptionExpiration {
            execution_id: String::from("0002b331.6b2cb5e6.01.01"),
            instrument_id,
            signed_qty: dec!(-3),
            ts_event,
            lapsed: false,
        };
        let before = expiration(spxw.id, UnixNanos::from(spxw.expiration_ns.as_u64() - 1));
        let at = expiration(spxw.id, spxw.expiration_ns);
        let not_expired = expiration(other, after(&spxw, 1));

        let kept = at_expiration(
            std::slice::from_ref(&spxw),
            vec![before, at.clone(), not_expired],
        );

        assert_eq!(kept, vec![at]);
    }

    // A snapshot between two of IB's expiration executions does not replace the quantity they
    // close together
    #[rstest]
    fn test_option_partly_closed_between_snapshots_is_delivered_in_full() {
        let option = option(&spxw_put());
        let mut tracker = OptionDeliveryTracker::default();
        observe(
            &mut tracker,
            &option,
            &[short_report(&option, "10")],
            after(&option, 1),
        );
        observe(
            &mut tracker,
            &option,
            &[short_report(&option, "7")],
            after(&option, 2),
        );
        let expirations = AHashMap::from([(option.id, executed(dec!(-10), false))]);

        let states = tracker.observe(
            std::slice::from_ref(&option),
            after(&option, 3),
            AccountId::from(ACCOUNT),
            &[],
            Some(&expirations),
            |_| true,
        );

        assert_eq!(
            states,
            vec![ExpiredOptionState::Delivered {
                option: Box::new(option),
                signed_qty: dec!(-10),
                lapsed: false,
            }],
        );
    }

    // An option a snapshot held, omitted without an execution, waits an interval for the
    // execution that tells a lapse from an exercise before it is delivered in the held quantity
    #[rstest]
    fn test_held_option_omitted_without_an_execution_waits_an_interval() {
        let option = option(&spxw_put());
        let mut tracker = OptionDeliveryTracker::default();
        observe(
            &mut tracker,
            &option,
            &[short_report(&option, "10")],
            after(&option, 1),
        );

        let omitted = observe(&mut tracker, &option, &[], after(&option, 2));
        let within_interval = observe(
            &mut tracker,
            &option,
            &[],
            after(&option, 1 + RETRY_INTERVAL_NS),
        );
        let after_interval = observe(
            &mut tracker,
            &option,
            &[],
            after(&option, 2 + RETRY_INTERVAL_NS),
        );

        assert!(omitted.is_empty());
        assert!(within_interval.is_empty());
        assert_eq!(
            after_interval,
            vec![ExpiredOptionState::Delivered {
                option: Box::new(option),
                signed_qty: dec!(-10),
                lapsed: false,
            }],
        );
    }

    // An expiration execution does not settle an option IB still reports held
    #[rstest]
    fn test_option_ib_still_holds_is_not_delivered_on_expiration_execution() {
        let option = option(&spxw_put());
        let mut tracker = OptionDeliveryTracker::default();
        let reports = [short_report(&option, "10")];
        let expirations = AHashMap::from([(option.id, executed(dec!(-10), false))]);

        let states = tracker.observe(
            std::slice::from_ref(&option),
            after(&option, 1),
            AccountId::from(ACCOUNT),
            &reports,
            Some(&expirations),
            |_| true,
        );

        assert!(states.is_empty());
    }

    #[rstest]
    fn test_reported_delivery_still_open_later_is_flagged() {
        let option = option(&spxw_put());
        let mut tracker = OptionDeliveryTracker::default();
        observe(
            &mut tracker,
            &option,
            &[short_report(&option, "10")],
            after(&option, 1),
        );
        observe(&mut tracker, &option, &[], after(&option, 2));
        tracker.mark_reported(option.id, after(&option, 3));

        let within_grace = observe(
            &mut tracker,
            &option,
            &[],
            after(&option, 3 + SETTLE_GRACE_NS),
        );
        let after_grace = observe(
            &mut tracker,
            &option,
            &[],
            after(&option, 4 + SETTLE_GRACE_NS),
        );

        assert!(within_grace.is_empty());
        assert_eq!(after_grace, vec![unsettled(&option, NOT_SETTLED)]);
    }

    #[rstest]
    fn test_settled_option_leaves_tracker() {
        let option = option(&spxw_put());
        let mut tracker = OptionDeliveryTracker::default();
        observe(
            &mut tracker,
            &option,
            &[short_report(&option, "10")],
            after(&option, 1),
        );

        tracker.observe(
            &[],
            after(&option, 2),
            AccountId::from(ACCOUNT),
            &[],
            Some(&AHashMap::new()),
            |_| true,
        );
        let states = observe(&mut tracker, &option, &[], after(&option, 3));

        assert_eq!(states, vec![unsettled(&option, NOT_SEEN_HELD)]);
    }

    #[rstest]
    fn test_settlement_terms_for_reported_contracts() {
        assert_eq!(
            settlement_terms(Some(&spxw_put())),
            Ok(SettlementTerms::CashAtClose {
                underlying_contract_id: 416_904,
                date: time::Date::from_calendar_date(2026, time::Month::September, 8).unwrap(),
            }),
        );
        assert_eq!(
            settlement_terms(Some(&vixw_call())),
            Err(OPENING_SETTLEMENT)
        );
        assert_eq!(
            settlement_terms(Some(&tlt_call())),
            Ok(SettlementTerms::Physical)
        );

        let mut futures_option = spxw_put();
        futures_option.under_security_type = String::from("FUT");
        assert_eq!(
            settlement_terms(Some(&futures_option)),
            Ok(SettlementTerms::Physical)
        );
    }

    #[rstest]
    fn test_settlement_terms_fail_closed() {
        let spxw = spxw_put();
        let mut no_underlying = spxw.clone();
        no_underlying.under_contract_id = 0;
        let mut malformed_date = spxw.clone();
        malformed_date.contract.last_trade_date_or_contract_month = String::from("2026090X");
        malformed_date.real_expiration_date = String::from("2026090X");
        let mut no_real_expiration = spxw.clone();
        no_real_expiration.real_expiration_date = String::new();
        let mut forex_option = spxw;
        forex_option.under_security_type = String::from("CASH");

        assert_eq!(settlement_terms(None), Err(NO_CONTRACT_DETAILS));
        assert_eq!(settlement_terms(Some(&no_underlying)), Err(NO_UNDERLYING));
        assert_eq!(
            settlement_terms(Some(&malformed_date)),
            Err(NO_EXPIRATION_DATE)
        );
        assert_eq!(
            settlement_terms(Some(&no_real_expiration)),
            Err(NO_REAL_EXPIRATION_DATE)
        );
        assert_eq!(
            settlement_terms(Some(&forex_option)),
            Err(UNKNOWN_SETTLEMENT)
        );
    }

    #[rstest]
    #[case::put_in_the_money(OptionRight::Put, "6487.62", "12.38")]
    #[case::put_out_of_the_money(OptionRight::Put, "6512.10", "0.00")]
    #[case::call_in_the_money(OptionRight::Call, "6512.10", "12.10")]
    #[case::call_at_the_strike(OptionRight::Call, "6500.00", "0.00")]
    fn test_cash_payout_is_intrinsic_value_at_the_close(
        #[case] right: OptionRight,
        #[case] close: &str,
        #[case] expected: &str,
    ) {
        let mut details = spxw_put();
        details.contract.right = Some(right);

        let payout = cash_payout(&option(&details), Price::from(close)).unwrap();

        assert_eq!(payout, Price::from(expected));
    }

    #[rstest]
    fn test_physically_settled_option_closes_at_zero() {
        let tlt = option(&tlt_call());

        let payout = settlement_payout(&tlt, SettlementTerms::Physical, None);

        assert_eq!(payout, Ok(Price::from("0.00")));
    }

    #[rstest]
    fn test_cash_settled_option_pays_at_the_published_close() {
        let spxw = spxw_put();
        let terms = settlement_terms(Some(&spxw)).unwrap();

        let unpublished = settlement_payout(&option(&spxw), terms, None);
        let published = settlement_payout(&option(&spxw), terms, Some(Price::from("6487.62")));

        assert_eq!(unpublished, Err(CLOSE_NOT_PUBLISHED));
        assert_eq!(published, Ok(Price::from("12.38")));
    }

    #[rstest]
    fn test_daily_close_selects_the_expiration_date() {
        let date = time::Date::from_calendar_date(2026, time::Month::September, 8).unwrap();
        let bar = |date: time::Date, close: f64| Bar {
            date: BarTimestamp::Date(date),
            open: close,
            high: close,
            low: close,
            close,
            volume: 0.0,
            wap: 0.0,
            count: 0,
        };
        let bars = [
            bar(date.previous_day().unwrap(), 6480.25),
            bar(date, 6487.62),
        ];

        assert_eq!(
            daily_close(&bars, date, 2).unwrap(),
            Some(Price::from("6487.62"))
        );
        assert_eq!(daily_close(&bars[..1], date, 2).unwrap(), None);
    }

    // An option left open is logged once per reason, and again when the reason changes
    #[rstest]
    fn test_unsettled_option_is_flagged_again_for_a_new_reason() {
        let option = option(&spxw_put());
        let mut tracker = OptionDeliveryTracker::default();

        let ts_flagged = after(&option, 1);
        let first = tracker.unsettled(&option, CLOSE_NOT_PUBLISHED, ts_flagged);
        let again = tracker.unsettled(&option, CLOSE_NOT_PUBLISHED, ts_flagged);
        let changed = tracker.unsettled(&option, NOT_AT_CLOSE, ts_flagged);

        assert_eq!(first, Some(unsettled(&option, CLOSE_NOT_PUBLISHED)));
        assert_eq!(again, None);
        assert_eq!(changed, Some(unsettled(&option, NOT_AT_CLOSE)));
    }

    #[rstest]
    fn test_regular_session_close_on_the_expiration_date() {
        let date = time::Date::from_calendar_date(2026, time::Month::September, 8).unwrap();
        let spx = spx_index();

        let close = regular_session_close(&spx, date);
        let closed = regular_session_close(&spx, date.next_day().unwrap());
        let unlisted = regular_session_close(&spx, date.previous_day().unwrap());

        assert_eq!(close, Some(option(&spxw_put()).expiration_ns));
        assert_eq!(closed, None);
        assert_eq!(unlisted, None);
    }

    // An index option settles at its underlying's close only when its last trade is at that
    // session's close: one that stops trading earlier may settle on another print
    #[rstest]
    #[case::at_the_close("15:00:00", "US/Central", Ok(Price::from("12.38")))]
    #[case::same_instant_other_zone("16:00:00", "US/Eastern", Ok(Price::from("12.38")))]
    #[case::before_the_close("11:00:00", "US/Central", Err(NOT_AT_CLOSE))]
    fn test_close_payout_requires_the_last_trade_at_the_session_close(
        #[case] last_trade_time: &str,
        #[case] time_zone_id: &str,
        #[case] expected: Result<Price, &'static str>,
    ) {
        let mut details = spxw_put();
        details.last_trade_time = last_trade_time.to_string();
        details.time_zone_id = time_zone_id.to_string();
        let date = time::Date::from_calendar_date(2026, time::Month::September, 8).unwrap();
        let underlying = UnderlyingClose {
            session_close: regular_session_close(&spx_index(), date),
            close: Some(Price::from("6487.62")),
        };

        let payout = close_payout(
            &option(&details),
            settlement_terms(Some(&details)).unwrap(),
            underlying,
        );

        assert_eq!(payout, expected);
    }

    #[rstest]
    fn test_close_payout_without_the_listed_session_stays_open() {
        let spxw = spxw_put();
        let underlying = UnderlyingClose {
            session_close: None,
            close: Some(Price::from("6487.62")),
        };

        let payout = close_payout(
            &option(&spxw),
            settlement_terms(Some(&spxw)).unwrap(),
            underlying,
        );

        assert_eq!(payout, Err(NOT_AT_CLOSE));
    }

    // An option IB lapsed whose terms give no payout closes at zero, as a lapse fill would
    // close it; a close IB has yet to publish is still waited for
    #[rstest]
    #[case::lapsed_unknown_settlement(true, Err(UNKNOWN_SETTLEMENT), Ok(Price::from("0.00")))]
    #[case::lapsed_not_at_close(true, Err(NOT_AT_CLOSE), Ok(Price::from("0.00")))]
    #[case::lapsed_no_details(true, Err(NO_CONTRACT_DETAILS), Ok(Price::from("0.00")))]
    #[case::lapsed_close_unpublished(true, Err(CLOSE_NOT_PUBLISHED), Err(CLOSE_NOT_PUBLISHED))]
    #[case::lapsed_with_terms(true, Ok(Price::from("12.38")), Ok(Price::from("12.38")))]
    #[case::exercised_unknown_settlement(false, Err(UNKNOWN_SETTLEMENT), Err(UNKNOWN_SETTLEMENT))]
    fn test_lapsed_payout(
        #[case] lapsed: bool,
        #[case] payout: Result<Price, &'static str>,
        #[case] expected: Result<Price, &'static str>,
    ) {
        let spxw = option(&spxw_put());

        assert_eq!(lapsed_payout(&spxw, lapsed, payout), expected);
    }
}
