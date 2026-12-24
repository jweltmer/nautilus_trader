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

//! Retiring expired instruments leaves a backtest's trading outcomes unchanged.

use std::{cell::RefCell, fmt::Display, rc::Rc};

use nautilus_backtest::{
    config::{BacktestEngineConfig, SimulatedVenueConfig},
    engine::BacktestEngine,
    result::CanonicalBacktestResult,
};
use nautilus_common::{
    actor::DataActor,
    cache::Cache,
    messages::execution::{
        BatchCancelOrders, BatchModifyOrders, CancelAllOrders, CancelOrder, ModifyOrder,
        TradingCommand,
    },
    msgbus::{self, MessagingSwitchboard},
};
use nautilus_core::{DurationNanos, UUID4, UnixNanos};
use nautilus_execution::models::{
    fee::{FeeModelAny, MakerTakerFeeModel},
    latency::{LatencyModelHandle, StaticLatencyModel},
};
use nautilus_model::{
    data::{
        Bar, BarSpecification, BarType, BookOrder, Data, FundingRateUpdate, InstrumentClose,
        InstrumentStatus, MarkPriceUpdate, OrderBookDelta, OrderBookDeltas, OrderBookDepth,
        QuoteTick, TradeTick,
    },
    enums::{
        AccountType, AggregationSource, AggressorSide, AssetClass, BarAggregation, BookAction,
        BookType, ContingencyType, InstrumentCloseType, MarketStatusAction, OmsType, OptionKind,
        OrderSide, OrderType, PriceType, RecordFlag, SettlementType,
    },
    events::OrderEventAny,
    identifiers::{
        ClientOrderId, InstrumentId, StrategyId, Symbol, TradeId, Venue, new_generic_spread_id,
    },
    instruments::{
        Equity, FuturesContract, Instrument, InstrumentAny, OptionContract,
        stubs::{crypto_perpetual_ethusdt, option_contract_appl, option_spread},
    },
    orders::{Order, OrderAny, OrderTestBuilder},
    types::{Currency, Money, Price, Quantity},
};
use nautilus_trading::{Strategy, StrategyConfig, StrategyCore, nautilus_strategy};
use rstest::rstest;
use rust_decimal::Decimal;
use ustr::Ustr;

fn send_execution_command(command: TradingCommand) {
    msgbus::send_trading_command(MessagingSwitchboard::exec_engine_execute(), command);
}

// A spread with a retired leg cannot be added, which shows the leg retired
fn assert_retired(engine: &mut BacktestEngine, instrument_id: InstrumentId) {
    let mut spread = option_spread();
    spread.id = new_generic_spread_id(&[
        (instrument_id, 1),
        (
            InstrumentId::new(Symbol::from("UNLISTED"), instrument_id.venue),
            -1,
        ),
    ])
    .unwrap();
    let spread = InstrumentAny::OptionSpread(spread);
    assert_eq!(
        engine.add_instrument(&spread).unwrap_err().to_string(),
        format!(
            "Cannot add spread {}: its leg {instrument_id} is retired",
            spread.id()
        )
    );
}

// What the probe strategy does once replay reaches an action's time
#[derive(Debug, Clone, Copy)]
enum ProbeAction {
    // Submits a limit buy
    Submit(InstrumentId),
    // Sends a modify and a cancel for the strategy's first order on it, a batch modify and
    // a batch cancel for all its orders on it, and a cancel-all.
    ModifyAndCancel(InstrumentId),
    // Submits a limit buy on each instrument, the two OUO with each other
    Ouo(InstrumentId, InstrumentId),
    // Submits a bracket with a limit entry
    Bracket(InstrumentId),
    // Submits an OTO list of a limit parent on the first instrument and a limit child on
    // the second.
    Oto(InstrumentId, InstrumentId),
    // Submits an OTO market buy on the first instrument with two children which are OCO
    // with each other: a marketable limit sell on the first instrument and a limit sell on
    // the second.
    OcoAcross(InstrumentId, InstrumentId),
    // Purges the instrument from the cache
    Purge(InstrumentId),
}

// Buys each instrument on its first quote, acts once replay reaches each action's time,
// and records every order event it receives in order.
#[derive(Debug)]
struct RetirementProbeStrategy {
    core: StrategyCore,
    instrument_ids: Vec<InstrumentId>,
    actions: Vec<(UnixNanos, ProbeAction)>,
    cache: Rc<RefCell<Cache>>,
    events: Rc<RefCell<Vec<String>>>,
    bought: Vec<InstrumentId>,
    next_action: usize,
    lists: usize,
}

impl RetirementProbeStrategy {
    fn new(
        instrument_ids: Vec<InstrumentId>,
        actions: Vec<(UnixNanos, ProbeAction)>,
        cache: Rc<RefCell<Cache>>,
        events: Rc<RefCell<Vec<String>>>,
    ) -> Self {
        Self {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(StrategyId::from("PROBE-001")),
                ..Default::default()
            }),
            instrument_ids,
            actions,
            cache,
            events,
            bought: Vec::new(),
            next_action: 0,
            lists: 0,
        }
    }

    // A limit order, an OTO parent of `child` or an OTO child of `parent`
    fn limit(
        &self,
        id: &str,
        instrument_id: InstrumentId,
        child: Option<&str>,
        parent: Option<&str>,
    ) -> OrderAny {
        let side = if parent.is_some() {
            OrderSide::Sell
        } else {
            OrderSide::Buy
        };
        let mut builder = OrderTestBuilder::new(OrderType::Limit);
        builder
            .trader_id(self.trader_id().unwrap())
            .strategy_id(StrategyId::from("PROBE-001"))
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from(id))
            .side(side)
            .quantity(Quantity::from(1))
            .price(Price::from(if side == OrderSide::Buy {
                "1.00"
            } else {
                "2.00"
            }));

        if let Some(child) = child {
            builder
                .contingency_type(ContingencyType::Oto)
                .linked_order_ids(vec![ClientOrderId::from(child)]);
        }

        if let Some(parent) = parent {
            builder.parent_order_id(ClientOrderId::from(parent));
        }
        builder.build()
    }

    // Limit buys on two instruments, OUO with each other
    fn ouo(&self, list: usize, first_id: InstrumentId, second_id: InstrumentId) -> Vec<OrderAny> {
        let ids = [1, 2].map(|leg| ClientOrderId::from(format!("O-OUO-{list}-{leg}").as_str()));
        [(ids[0], first_id, ids[1]), (ids[1], second_id, ids[0])]
            .map(|(id, instrument_id, sibling)| {
                OrderTestBuilder::new(OrderType::Limit)
                    .trader_id(self.trader_id().unwrap())
                    .strategy_id(StrategyId::from("PROBE-001"))
                    .instrument_id(instrument_id)
                    .client_order_id(id)
                    .side(OrderSide::Buy)
                    .quantity(Quantity::from(2))
                    .price(Price::from("1.00"))
                    .contingency_type(ContingencyType::Ouo)
                    .linked_order_ids(vec![sibling])
                    .build()
            })
            .into()
    }

    // An OTO market buy parent whose two children are OCO with each other
    fn oco_across(
        &self,
        list: usize,
        live_id: InstrumentId,
        other_id: InstrumentId,
    ) -> Vec<OrderAny> {
        let parent_id = ClientOrderId::from(format!("O-OCO-{list}-PARENT").as_str());
        let live_child_id = ClientOrderId::from(format!("O-OCO-{list}-LIVE").as_str());
        let other_child_id = ClientOrderId::from(format!("O-OCO-{list}-OTHER").as_str());
        let trader_id = self.trader_id().unwrap();
        let strategy_id = StrategyId::from("PROBE-001");

        let parent = OrderTestBuilder::new(OrderType::Market)
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(live_id)
            .client_order_id(parent_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from(1))
            .contingency_type(ContingencyType::Oto)
            .linked_order_ids(vec![live_child_id, other_child_id])
            .build();
        let child = |id, instrument_id, sibling, price: &str| {
            OrderTestBuilder::new(OrderType::Limit)
                .trader_id(trader_id)
                .strategy_id(strategy_id)
                .instrument_id(instrument_id)
                .client_order_id(id)
                .side(OrderSide::Sell)
                .quantity(Quantity::from(1))
                .price(Price::from(price))
                .parent_order_id(parent_id)
                .contingency_type(ContingencyType::Oco)
                .linked_order_ids(vec![sibling])
                .build()
        };

        vec![
            parent,
            child(live_child_id, live_id, other_child_id, "1.00"),
            child(other_child_id, other_id, live_child_id, "2.00"),
        ]
    }

    fn act(&mut self, action: ProbeAction, ts: UnixNanos) -> anyhow::Result<()> {
        self.lists += 1;
        let list = self.lists;

        match action {
            ProbeAction::Submit(instrument_id) => {
                let order = self.limit(&format!("O-PROBE-{list}"), instrument_id, None, None);
                self.submit_order(order, None, None, None)
            }
            ProbeAction::ModifyAndCancel(instrument_id) => {
                let mut orders: Vec<OrderAny> = self
                    .cache
                    .borrow()
                    .orders(None, Some(&instrument_id), None, None, None)
                    .into_iter()
                    .map(|order| order.cloned())
                    .collect();
                orders.sort_by_key(|order| (order.ts_init(), order.client_order_id()));
                let trader_id = self.trader_id().unwrap();
                let strategy_id = StrategyId::from("PROBE-001");
                let modify = |order: &OrderAny| {
                    ModifyOrder::new(
                        trader_id,
                        None,
                        strategy_id,
                        instrument_id,
                        order.client_order_id(),
                        order.venue_order_id(),
                        Some(Quantity::from(2)),
                        None,
                        None,
                        UUID4::new(),
                        ts,
                        None,
                        None,
                    )
                };
                let cancel = |order: &OrderAny| {
                    CancelOrder::new(
                        trader_id,
                        None,
                        strategy_id,
                        instrument_id,
                        order.client_order_id(),
                        order.venue_order_id(),
                        UUID4::new(),
                        ts,
                        None,
                        None,
                    )
                };
                let commands = [
                    TradingCommand::ModifyOrder(modify(&orders[0])),
                    TradingCommand::CancelOrder(cancel(&orders[0])),
                    TradingCommand::ModifyOrders(BatchModifyOrders::new(
                        trader_id,
                        None,
                        strategy_id,
                        instrument_id,
                        orders.iter().map(modify).collect(),
                        UUID4::new(),
                        ts,
                        None,
                        None,
                    )),
                    TradingCommand::CancelOrders(BatchCancelOrders::new(
                        trader_id,
                        None,
                        strategy_id,
                        instrument_id,
                        orders.iter().map(cancel).collect(),
                        UUID4::new(),
                        ts,
                        None,
                        None,
                    )),
                    TradingCommand::CancelAllOrders(CancelAllOrders::new(
                        trader_id,
                        None,
                        strategy_id,
                        instrument_id,
                        None,
                        UUID4::new(),
                        ts,
                        None,
                        None,
                    )),
                ];
                commands.into_iter().for_each(send_execution_command);
                Ok(())
            }
            ProbeAction::Ouo(first_id, second_id) => {
                let orders = self.ouo(list, first_id, second_id);
                self.submit_order_list(orders, None, None, None)
            }
            ProbeAction::Bracket(instrument_id) => {
                let orders = self
                    .order()
                    .bracket()
                    .instrument_id(instrument_id)
                    .order_side(OrderSide::Buy)
                    .quantity(Quantity::from(1))
                    .entry_order_type(OrderType::Limit)
                    .entry_price(Price::from("1.00"))
                    .tp_price(Price::from("2.00"))
                    .sl_trigger_price(Price::from("0.50"))
                    .call();
                self.submit_order_list(orders, None, None, None)
            }
            ProbeAction::Oto(parent_instrument_id, child_instrument_id) => {
                let parent_id = format!("O-OTO-{list}-PARENT");
                let child_id = format!("O-OTO-{list}-CHILD");
                let parent = self.limit(&parent_id, parent_instrument_id, Some(&child_id), None);
                let child = self.limit(&child_id, child_instrument_id, None, Some(&parent_id));
                self.submit_order_list(vec![parent, child], None, None, None)
            }
            ProbeAction::OcoAcross(live_id, other_id) => {
                let orders = self.oco_across(list, live_id, other_id);
                self.submit_order_list(orders, None, None, None)
            }
            ProbeAction::Purge(instrument_id) => {
                self.cache.borrow_mut().purge_instrument(instrument_id);
                Ok(())
            }
        }
    }
}

impl DataActor for RetirementProbeStrategy {
    fn on_start(&mut self) -> anyhow::Result<()> {
        for instrument_id in self.instrument_ids.clone() {
            self.subscribe_quotes(instrument_id, None, None);
        }
        Ok(())
    }

    fn on_reset(&mut self) -> anyhow::Result<()> {
        self.bought.clear();
        self.next_action = 0;
        self.lists = 0;
        Ok(())
    }

    fn on_quote(&mut self, quote: &QuoteTick) -> anyhow::Result<()> {
        while let Some(&(ts_action, action)) = self.actions.get(self.next_action)
            && ts_action <= quote.ts_init
        {
            self.next_action += 1;
            self.act(action, quote.ts_init)?;
        }

        if self.bought.contains(&quote.instrument_id) {
            return Ok(());
        }
        self.bought.push(quote.instrument_id);
        let order = self.order().market(
            quote.instrument_id,
            OrderSide::Buy,
            Quantity::from(1),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        self.submit_order(order, None, None, None)
    }
}

nautilus_strategy!(RetirementProbeStrategy, {
    fn on_order_event(&mut self, event: OrderEventAny) {
        self.events.borrow_mut().push(describe_order_event(&event));
    }
});

// Masks the random part of an identifier, a trailing UUID
fn stable_id(id: impl Display) -> String {
    let id = id.to_string();
    let is_uuid = |tail: &str| {
        tail.char_indices().all(|(index, c)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
    };

    match id.len().checked_sub(36) {
        Some(start) if id.is_char_boundary(start) && is_uuid(&id[start..]) => {
            format!("{}UUID", &id[..start])
        }
        _ => id,
    }
}

// Describes an order event without its random identifiers. Venue order IDs show that a
// retired instrument's temporary engine continues the expired engine's sequence.
fn describe_order_event(event: &OrderEventAny) -> String {
    let client_order_id = stable_id(event.client_order_id());
    let detail = match event {
        OrderEventAny::Rejected(event) => event.reason.to_string(),
        OrderEventAny::ModifyRejected(event) => event.reason.to_string(),
        OrderEventAny::CancelRejected(event) => event.reason.to_string(),
        OrderEventAny::Updated(event) => {
            format!(
                "{} {:?} {:?}",
                event.quantity, event.price, event.trigger_price
            )
        }
        OrderEventAny::Filled(event) => {
            format!(
                "{} @ {} {:?} {:?} {} {:?} {}",
                event.last_qty,
                event.last_px,
                event.order_side,
                event.liquidity_side,
                stable_id(event.trade_id),
                event.position_id.map(stable_id),
                event
                    .commission
                    .map_or_default(|commission| commission.to_string()),
            )
        }
        _ => String::new(),
    };
    format!(
        "{} {:?} {} {client_order_id} {:?} {:?} {detail}",
        event.ts_event(),
        event.event_type(),
        event.instrument_id(),
        event.venue_order_id().map(stable_id),
        event.account_id(),
    )
}

const ROLLING_STRIKES: [u32; 5] = [140, 145, 150, 155, 160];

const fn rolling_expiry(index: u64) -> u64 {
    (index + 1) * 1_000_000
}

fn rolling_book_call(venue: Venue, strike: u32, expiration_ns: u64) -> InstrumentAny {
    let symbol = Symbol::from(format!("AAPL-{expiration_ns}-C{strike}").as_str());
    InstrumentAny::OptionContract(
        OptionContract::builder()
            .instrument_id(InstrumentId::new(symbol, venue))
            .raw_symbol(symbol)
            .asset_class(AssetClass::Equity)
            .exchange(Ustr::from(venue.as_str()))
            .underlying(Ustr::from("AAPL"))
            .underlying_instrument_id(InstrumentId::new(Symbol::from("AAPL"), venue))
            .settlement_type(SettlementType::Cash)
            .option_kind(OptionKind::Call)
            .strike_price(Price::new(f64::from(strike), 2))
            .quote_currency(Currency::USD())
            .settlement_currency(Currency::USD())
            .strike_currency(Currency::USD())
            .activation_ns(UnixNanos::default())
            .expiration_ns(UnixNanos::from(expiration_ns))
            .price_precision(2)
            .price_increment(Price::from("0.01"))
            .multiplier(Quantity::from(100))
            .lot_size(Quantity::from(1))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap(),
    )
}

fn rolling_book_future(venue: Venue, symbol: &str, expiration_ns: u64) -> InstrumentAny {
    InstrumentAny::FuturesContract(
        FuturesContract::builder()
            .instrument_id(InstrumentId::new(Symbol::from(symbol), venue))
            .raw_symbol(Symbol::from(symbol))
            .asset_class(AssetClass::Equity)
            .exchange(Ustr::from(venue.as_str()))
            .underlying(Ustr::from("AAPL"))
            .activation_ns(UnixNanos::default())
            .expiration_ns(UnixNanos::from(expiration_ns))
            .currency(Currency::USD())
            .price_precision(2)
            .price_increment(Price::from("0.01"))
            .multiplier(Quantity::from(1))
            .lot_size(Quantity::from(1))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap(),
    )
}

fn rolling_book_quote(instrument_id: InstrumentId, ts: u64) -> Data {
    Data::Quote(QuoteTick::new(
        instrument_id,
        Price::from("1.00"),
        Price::from("1.10"),
        Quantity::from(1),
        Quantity::from(1),
        ts.into(),
        ts.into(),
    ))
}

// A book snapshot of one bid and one ask, with order IDs for an L3 book
fn rolling_book_snapshot(instrument_id: InstrumentId, bid: &str, ask: &str, ts: u64) -> Data {
    let add = |side, price: &str, order_id, flags| {
        OrderBookDelta::new(
            instrument_id,
            BookAction::Add,
            BookOrder::new(side, Price::from(price), Quantity::from(1), order_id),
            flags,
            ts,
            ts.into(),
            ts.into(),
        )
    };
    let snapshot = RecordFlag::F_SNAPSHOT as u8;
    Data::BookDeltas(Box::new(OrderBookDeltas::new(
        instrument_id,
        vec![
            OrderBookDelta::clear(instrument_id, ts, ts.into(), ts.into()),
            add(OrderSide::Buy, bid, 1, snapshot),
            add(OrderSide::Sell, ask, 2, snapshot | RecordFlag::F_LAST as u8),
        ],
    )))
}

// The venue variant the retirement probe trades on
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeVenue {
    L1,
    L2,
    L3,
    OtoFullTrigger,
    Latency,
    Hedging,
    RandomIds,
    // Liquidates on any maintenance margin, with the delivered future on the probe venue
    Liquidation,
}

// What the probe purges from the cache, and what then needs the purged definition
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbePurge {
    Nothing,
    // Two retired calls nothing needs again until reset
    Untouched,
    // The same two calls once expired but before the expiry timer that retires them
    BeforeRetirement,
    // A retired call before a changed definition of it replays
    BeforeRedefinition,
    // A retired call before commands for it
    BeforeCommand,
}

// A rolling book of cash-settled calls over consecutive expiries, alternating out of and
// into the money, each quoted shortly before it expires. The underlying registers first, so
// a call's raw ID is its index plus two. A future is bought and settles against the book at
// expiry, and a physically settled call delivers a future on another venue, whose expiry
// timer runs first, so the future has expired when the call delivers it.
struct RollingBook {
    engine: BacktestEngine,
    calls: Vec<InstrumentAny>,
    future: InstrumentAny,
    physical: InstrumentAny,
    delivered: InstrumentAny,
}

fn rolling_option_book_engine(
    venue: Venue,
    delivery_venue: Venue,
    retire: bool,
    use_message_queue: bool,
    probe_venue: ProbeVenue,
) -> RollingBook {
    const EXPIRIES: u64 = 8;
    const DELIVERY_EXPIRY: u64 = rolling_expiry(2) + 250_000;

    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let book_type = match probe_venue {
        ProbeVenue::L2 => BookType::L2_MBP,
        ProbeVenue::L3 => BookType::L3_MBO,
        _ => BookType::L1_MBP,
    };
    let latency_model = (probe_venue == ProbeVenue::Latency).then(|| {
        LatencyModelHandle::new(StaticLatencyModel::new(
            DurationNanos::default(),
            DurationNanos::new(10),
            DurationNanos::new(20),
            DurationNanos::new(30),
        ))
    });
    let oms_type = if probe_venue == ProbeVenue::Hedging {
        OmsType::Hedging
    } else {
        OmsType::Netting
    };

    for (venue, book_type, latency_model, liquidation) in [
        (
            venue,
            book_type,
            latency_model,
            probe_venue == ProbeVenue::Liquidation,
        ),
        (delivery_venue, BookType::L1_MBP, None, false),
    ] {
        let venue_config = SimulatedVenueConfig::builder()
            .venue(venue)
            .oms_type(oms_type)
            .account_type(AccountType::Margin)
            .book_type(book_type)
            .starting_balances(vec![Money::from("1_000_000 USD")])
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
            .maybe_latency_model(latency_model)
            .use_message_queue(use_message_queue)
            .oto_full_trigger(probe_venue == ProbeVenue::OtoFullTrigger)
            .use_random_ids(probe_venue == ProbeVenue::RandomIds)
            .liquidation_enabled(liquidation)
            .liquidation_trigger_ratio(1e9)
            .retire_expired_instruments(retire)
            .build()
            .unwrap();
        engine.add_venue(venue_config).unwrap();
    }

    let underlying = InstrumentAny::Equity(
        Equity::builder()
            .instrument_id(InstrumentId::new(Symbol::from("AAPL"), venue))
            .raw_symbol(Symbol::from("AAPL"))
            .currency(Currency::USD())
            .price_precision(2)
            .price_increment(Price::from("0.01"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap(),
    );
    engine.add_instrument(&underlying).unwrap();

    let mut calls = Vec::new();
    let mut data = Vec::new();
    let quote = |data: &mut Vec<Data>, instrument_id, ts: u64| {
        if book_type != BookType::L1_MBP {
            data.push(rolling_book_snapshot(instrument_id, "1.00", "1.10", ts - 1));
        }
        data.push(rolling_book_quote(instrument_id, ts));
    };

    for index in 0..EXPIRIES {
        let spot = if index % 2 == 0 { "140.00" } else { "160.00" };
        let ts_spot = rolling_expiry(index) - 300;

        if book_type != BookType::L1_MBP {
            data.push(rolling_book_snapshot(
                underlying.id(),
                spot,
                spot,
                ts_spot - 1,
            ));
        }
        data.push(Data::Trade(TradeTick::new(
            underlying.id(),
            Price::from(spot),
            Quantity::from(100),
            AggressorSide::NoAggressor,
            TradeId::from(format!("T-{index}").as_str()),
            ts_spot.into(),
            ts_spot.into(),
        )));

        for strike in ROLLING_STRIKES {
            let call = rolling_book_call(venue, strike, rolling_expiry(index));
            engine.add_instrument(&call).unwrap();
            quote(&mut data, call.id(), rolling_expiry(index) - 200);
            calls.push(call);
        }
    }

    let future = rolling_book_future(venue, "AAPL-FUT", rolling_expiry(1) + 500_000);
    engine.add_instrument(&future).unwrap();
    quote(&mut data, future.id(), rolling_expiry(1) + 500_000 - 200);

    let delivery_venue = if probe_venue == ProbeVenue::Liquidation {
        venue
    } else {
        delivery_venue
    };
    let InstrumentAny::FuturesContract(mut delivered) =
        rolling_book_future(delivery_venue, "AAPL-DLV", DELIVERY_EXPIRY)
    else {
        unreachable!()
    };

    // Maintenance margin on the delivered position breaches the liquidation ratio
    delivered.margin_maint = Decimal::new(1, 1);
    let delivered = InstrumentAny::FuturesContract(delivered);
    let later = rolling_book_future(delivery_venue, "AAPL-LATER", rolling_expiry(6) + 250_000);
    let InstrumentAny::OptionContract(mut physical) =
        rolling_book_call(venue, 150, DELIVERY_EXPIRY)
    else {
        unreachable!()
    };
    physical.id = InstrumentId::new(Symbol::from("AAPL-DLV-C150"), venue);
    physical.raw_symbol = physical.id.symbol;
    physical.underlying_instrument_id = Some(delivered.id());
    physical.settlement_type = Some(SettlementType::Physical);
    let physical = InstrumentAny::OptionContract(physical);
    for instrument in [&delivered, &later, &physical] {
        engine.add_instrument(instrument).unwrap();
    }
    data.push(Data::Trade(TradeTick::new(
        delivered.id(),
        Price::from("160.00"),
        Quantity::from(1),
        AggressorSide::NoAggressor,
        TradeId::from("T-DLV"),
        (DELIVERY_EXPIRY - 300).into(),
        (DELIVERY_EXPIRY - 300).into(),
    )));
    quote(&mut data, physical.id(), DELIVERY_EXPIRY - 200);

    // The OCO probe on the live call acts on this quote
    let live = calls[3 * ROLLING_STRIKES.len() + 2].id();
    quote(&mut data, live, rolling_expiry(3) - 150);

    engine.add_data(data, None, true, true).unwrap();
    RollingBook {
        engine,
        calls,
        future,
        physical,
        delivered,
    }
}

// Market data of each type the exchange routes, for an instrument at `ts`
fn retired_market_data(instrument_id: InstrumentId, ts: u64) -> Vec<Data> {
    let bar_type = BarType::new(
        instrument_id,
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
        AggregationSource::External,
    );
    let order = |side, price: &str, order_id| {
        BookOrder::new(side, Price::from(price), Quantity::from(1), order_id)
    };
    let delta = |order, ts: u64| {
        OrderBookDelta::new(
            instrument_id,
            BookAction::Add,
            order,
            RecordFlag::F_LAST as u8,
            ts,
            ts.into(),
            ts.into(),
        )
    };
    vec![
        rolling_book_quote(instrument_id, ts),
        Data::Trade(TradeTick::new(
            instrument_id,
            Price::from("1.05"),
            Quantity::from(1),
            AggressorSide::Buy,
            TradeId::from(format!("T-RETIRED-{ts}").as_str()),
            (ts + 1).into(),
            (ts + 1).into(),
        )),
        Data::Bar(Bar::new(
            bar_type,
            Price::from("1.00"),
            Price::from("1.10"),
            Price::from("0.90"),
            Price::from("1.05"),
            Quantity::from(1),
            (ts + 2).into(),
            (ts + 2).into(),
        )),
        Data::MarkPrice(MarkPriceUpdate::new(
            instrument_id,
            Price::from("1.05"),
            (ts + 3).into(),
            (ts + 3).into(),
        )),
        Data::InstrumentStatus(InstrumentStatus::new(
            instrument_id,
            MarketStatusAction::Trading,
            (ts + 4).into(),
            (ts + 4).into(),
            None,
            None,
            None,
            None,
            None,
        )),
        Data::InstrumentClose(InstrumentClose::new(
            instrument_id,
            Price::from("1.05"),
            InstrumentCloseType::EndOfSession,
            (ts + 5).into(),
            (ts + 5).into(),
        )),
        Data::FundingRate(FundingRateUpdate::new(
            instrument_id,
            Decimal::new(1, 4),
            None,
            Some((ts + 7).into()),
            (ts + 6).into(),
            (ts + 6).into(),
        )),
        Data::BookDelta(delta(order(OrderSide::Buy, "0.95", 3), ts + 8)),
        Data::BookDeltas(Box::new(OrderBookDeltas::new(
            instrument_id,
            vec![delta(order(OrderSide::Sell, "1.15", 4), ts + 9)],
        ))),
        Data::BookDepth(Box::new(OrderBookDepth::new(
            instrument_id,
            [order(OrderSide::Buy, "0.95", 5)],
            [order(OrderSide::Sell, "1.15", 6)],
            [1],
            [1],
            RecordFlag::F_LAST as u8,
            ts + 10,
            (ts + 10).into(),
            (ts + 10).into(),
        ))),
    ]
}

fn with_init_ts(instrument: &InstrumentAny, ts: u64) -> InstrumentAny {
    let InstrumentAny::OptionContract(mut option) = instrument.clone() else {
        unreachable!()
    };
    option.ts_event = ts.into();
    option.ts_init = ts.into();
    InstrumentAny::OptionContract(option)
}

fn redefined(instrument: &InstrumentAny, ts: u64) -> Data {
    let InstrumentAny::OptionContract(mut option) = with_init_ts(instrument, ts) else {
        unreachable!()
    };
    option.margin_init += Decimal::ONE;
    Data::Instrument(Box::new(InstrumentAny::OptionContract(option)))
}

// Records each order's events in sequence, and the positions and account states, without
// random IDs.
fn trading_record(engine: &BacktestEngine, venues: &[Venue]) -> Vec<String> {
    let cache = engine.kernel().cache.borrow();
    let mut orders: Vec<String> = cache
        .orders(None, None, None, None, None)
        .iter()
        .map(|order| {
            let events: Vec<String> = order
                .events()
                .iter()
                .map(|event| describe_order_event(event))
                .collect();
            format!("{:?} {events:?}", order.status())
        })
        .collect();
    orders.sort();

    let mut positions: Vec<String> = cache
        .positions(None, None, None, None, None)
        .iter()
        .map(|position| {
            format!(
                "{} {} {:?} {:?} {} {} {} {:?} {:?} {:?} {} {:?}",
                stable_id(position.id),
                position.instrument_id,
                position.account_id,
                position.side,
                position.signed_qty,
                position.peak_qty,
                position.avg_px_open,
                position.avg_px_close,
                position.realized_pnl,
                position.commissions(),
                position.ts_opened,
                position.ts_closed,
            )
        })
        .collect();
    positions.sort();

    let states = venues.iter().flat_map(|venue| {
        let account = cache.account_for_venue(venue).unwrap();
        account
            .events()
            .into_iter()
            .map(|state| {
                let balances: Vec<_> = state
                    .balances
                    .iter()
                    .map(|balance| (balance.total, balance.locked, balance.free))
                    .collect();
                let margins: Vec<_> = state
                    .margins
                    .iter()
                    .map(|margin| (margin.instrument_id, margin.initial, margin.maintenance))
                    .collect();
                format!("{venue} {} {balances:?} {margins:?}", state.ts_event)
            })
            .collect::<Vec<_>>()
    });

    orders.into_iter().chain(positions).chain(states).collect()
}

const PURGED_REDEFINITION_TS: u64 = rolling_expiry(2) + 500_000;

// What one run produced: the events the strategy received in order, each order's events,
// positions and account states, the canonical result its reports derive from, and the
// error the run failed with.
struct RetirementRun {
    events: Vec<String>,
    record: Vec<String>,
    canonical: CanonicalBacktestResult,
    error: Option<String>,
}

// Runs a rolling option book `runs` times with a reset between, while the strategy acts on
// retired instruments, their market data keeps arriving, and their definitions replay,
// stopping at a failed run.
fn run_rolling_book_probe(
    retire: bool,
    use_message_queue: bool,
    probe_venue: ProbeVenue,
    purge: ProbePurge,
    runs: usize,
) -> (Vec<RetirementRun>, BacktestEngine) {
    let venue = Venue::from("OPRA");
    let delivery_venue = Venue::from("CME");
    let RollingBook {
        mut engine,
        calls,
        future,
        physical,
        delivered,
    } = rolling_option_book_engine(
        venue,
        delivery_venue,
        retire,
        use_message_queue,
        probe_venue,
    );
    let strike = ROLLING_STRIKES.len();

    // Calls from the first three expiries are retired by the time the probes reach them;
    // the fourth expiry's call still trades.
    let first = &calls[2];
    let second = &calls[strike + 2];
    let third = &calls[2 * strike + 2];
    let live = calls[3 * strike + 2].id();

    let mut data = vec![
        // Redefined before it expires and retires, so reset restores its initial definition
        redefined(second, rolling_expiry(1) - 500),
        // Redefined after it retires, which caches the definition without an event
        redefined(&calls[3], rolling_expiry(1) + 400),
        // Replayed unchanged after it retires
        Data::Instrument(Box::new(with_init_ts(first, rolling_expiry(2) - 50))),
    ];
    data.extend(retired_market_data(first.id(), rolling_expiry(2) - 100));
    data.extend(retired_market_data(third.id(), rolling_expiry(5) - 100));
    if purge == ProbePurge::BeforeRedefinition {
        data.push(redefined(first, PURGED_REDEFINITION_TS));
    }
    engine.add_data(data, None, true, true).unwrap();

    // Purges after the first call's unchanged replay, which caches it again, act on the
    // physically settled call's quote.
    let ts_purge = UnixNanos::from(rolling_expiry(2) + 100_000);
    let mut actions = match purge {
        ProbePurge::Nothing => vec![],
        ProbePurge::Untouched => vec![
            (ts_purge, ProbeAction::Purge(calls[4].id())),
            (ts_purge, ProbeAction::Purge(calls[1].id())),
        ],
        // Acts on the next expiry's quotes, which arrive before its expiry timer
        ProbePurge::BeforeRetirement => {
            let ts_expired = UnixNanos::from(rolling_expiry(0) + 100_000);
            vec![
                (ts_expired, ProbeAction::Purge(calls[4].id())),
                (ts_expired, ProbeAction::Purge(calls[1].id())),
            ]
        }
        ProbePurge::BeforeRedefinition => vec![(ts_purge, ProbeAction::Purge(first.id()))],
        // The risk engine denies a submit for an instrument the cache lacks, but not a cancel
        ProbePurge::BeforeCommand => vec![
            (ts_purge, ProbeAction::Purge(first.id())),
            (ts_purge, ProbeAction::ModifyAndCancel(first.id())),
        ],
    };

    let ts_probe = UnixNanos::from(rolling_expiry(3) - 200);
    let ts_late = UnixNanos::from(rolling_expiry(4) - 200);
    actions.extend([
        (ts_probe, ProbeAction::Submit(first.id())),
        (ts_probe, ProbeAction::ModifyAndCancel(first.id())),
        (ts_probe, ProbeAction::Bracket(first.id())),
        (ts_probe, ProbeAction::Oto(first.id(), live)),
        (ts_probe, ProbeAction::Oto(live, first.id())),
        (ts_probe, ProbeAction::Submit(future.id())),
        (ts_probe, ProbeAction::Submit(delivered.id())),
        (
            UnixNanos::from(rolling_expiry(3) - 150),
            ProbeAction::OcoAcross(live, first.id()),
        ),
        (
            UnixNanos::from(rolling_expiry(3) - 150),
            ProbeAction::Ouo(live, first.id()),
        ),
        (ts_late, ProbeAction::Submit(second.id())),
        (ts_late, ProbeAction::ModifyAndCancel(second.id())),
        (ts_late, ProbeAction::ModifyAndCancel(delivered.id())),
        (
            UnixNanos::from(rolling_expiry(6) - 200),
            ProbeAction::Submit(third.id()),
        ),
    ]);

    let mut instrument_ids: Vec<InstrumentId> = calls.iter().map(Instrument::id).collect();
    instrument_ids.extend([future.id(), physical.id()]);
    let events = Rc::new(RefCell::new(Vec::new()));
    engine
        .add_strategy(RetirementProbeStrategy::new(
            instrument_ids,
            actions,
            engine.kernel().cache(),
            Rc::clone(&events),
        ))
        .unwrap();

    let mut records = Vec::new();

    for run in 0..runs {
        if run > 0 {
            engine.reset().unwrap();
        }
        let error = engine
            .run(None, None, None, false)
            .err()
            .map(|e| format!("{e:#}"));

        if retire && error.is_none() {
            for instrument_id in [first.id(), second.id(), third.id(), future.id()] {
                assert_retired(&mut engine, instrument_id);
            }

            // The delivered future retires only once no position in it is open
            let delivered_open = engine.kernel().cache.borrow().has_positions_open(
                None,
                Some(&delivered.id()),
                None,
                None,
                None,
            );

            if delivered_open {
                assert_eq!(
                    engine
                        .retire_instrument(delivered.id())
                        .unwrap_err()
                        .to_string(),
                    format!("Cannot retire {}: positions are open", delivered.id())
                );
            } else {
                assert_retired(&mut engine, delivered.id());
            }
        }

        let failed = error.is_some();
        records.push(RetirementRun {
            events: events.take(),
            record: trading_record(&engine, &[venue, Venue::from("CME")]),
            canonical: engine.get_canonical_result().unwrap(),
            error,
        });

        if failed {
            break;
        }
    }

    (records, engine)
}

fn assert_runs_match(runs: &[RetirementRun], expected: &[RetirementRun]) {
    assert_eq!(runs.len(), expected.len());
    for (run, expected) in runs.iter().zip(expected) {
        assert_eq!(run.error, expected.error);
        assert_eq!(run.events, expected.events);
        assert_eq!(run.record, expected.record);
        assert_eq!(run.canonical.first_divergence(&expected.canonical), None);
    }
}

#[rstest]
fn test_retiring_expired_instruments_preserves_results(
    #[values(false, true)] use_message_queue: bool,
    #[values(
        ProbeVenue::L1,
        ProbeVenue::L2,
        ProbeVenue::L3,
        ProbeVenue::OtoFullTrigger,
        ProbeVenue::Latency,
        ProbeVenue::Hedging,
        ProbeVenue::RandomIds,
        ProbeVenue::Liquidation
    )]
    probe_venue: ProbeVenue,
) {
    // The second run replays over every retired engine rebuilt by reset
    let (expected, mut engine) = run_rolling_book_probe(
        false,
        use_message_queue,
        probe_venue,
        ProbePurge::Nothing,
        2,
    );
    engine.dispose();
    let (runs, mut engine) =
        run_rolling_book_probe(true, use_message_queue, probe_venue, ProbePurge::Nothing, 2);
    engine.dispose();

    assert_runs_match(&runs, &expected);

    // The probes reached retired instruments' expired engines, and submits are rejected.
    // Latency delays the later probes until their instruments have expired, and
    // liquidation closes the live call before them.
    let delivered = if probe_venue == ProbeVenue::Liquidation {
        "AAPL-DLV.OPRA"
    } else {
        "AAPL-DLV.CME"
    };
    let mut probes = vec![
        vec![
            "Rejected",
            "Contract AAPL-1000000-C150.OPRA has expired, expiration",
        ],
        vec!["Rejected", "Contract AAPL-FUT.OPRA has expired"],
    ];

    if probe_venue != ProbeVenue::Latency {
        // The future is delivered after its expiry timer, and expires only once
        probes.push(vec!["Filled", delivered, "EXPIRATION", "100 @ 150.00"]);
    }

    if !matches!(probe_venue, ProbeVenue::Latency | ProbeVenue::Liquidation) {
        probes.push(vec!["Rejected", "Rejected OTO order from O-OTO-4-PARENT"]);
    }

    // The OCO sibling of a fill on the live call is canceled with the retired call's next
    // sequential venue order ID.
    if !matches!(
        probe_venue,
        ProbeVenue::Latency | ProbeVenue::Liquidation | ProbeVenue::RandomIds
    ) {
        probes.push(vec!["Canceled", "O-OCO-8-OTHER Some(\"OPRA-4-"]);
    }

    // The delivered future's position is liquidated as without retirement
    if probe_venue == ProbeVenue::Liquidation {
        probes.push(vec!["Filled", delivered, "LIQUIDATION"]);
    }

    for probe in probes {
        assert!(
            runs[0]
                .events
                .iter()
                .any(|e| probe.iter().all(|part| e.contains(part))),
            "{probe:?} missing from {:#?}",
            runs[0].events
        );
    }
}

#[rstest]
fn test_retiring_expired_instruments_fails_closed_after_cache_purge(
    #[values(
        ProbePurge::Untouched,
        ProbePurge::BeforeRetirement,
        ProbePurge::BeforeRedefinition,
        ProbePurge::BeforeCommand
    )]
    purge: ProbePurge,
    #[values(false, true)] use_message_queue: bool,
) {
    let (expected, mut engine) =
        run_rolling_book_probe(false, use_message_queue, ProbeVenue::L1, purge, 1);
    engine.dispose();
    let (runs, mut engine) =
        run_rolling_book_probe(true, use_message_queue, ProbeVenue::L1, purge, 1);
    let (run, expected_run) = (&runs[0], &expected[0]);
    assert_eq!(expected_run.error, None);

    // Without retirement nothing needs the purged definitions
    let missing = "Retired instrument AAPL-1000000-C150.OPRA is no longer in the cache";

    match purge {
        ProbePurge::Untouched | ProbePurge::BeforeRetirement => {
            assert_runs_match(&runs, &expected);

            // Purged calls retire like the rest
            for symbol in ["AAPL-1000000-C145.OPRA", "AAPL-1000000-C160.OPRA"] {
                assert_retired(&mut engine, InstrumentId::from(symbol));
            }

            // A purged definition stays registered: the same one is a no-op and a
            // different one an error.
            let purged = rolling_book_call(Venue::from("OPRA"), 145, rolling_expiry(0));
            engine.add_instrument(&purged).unwrap();
            let InstrumentAny::OptionContract(mut changed) = purged else {
                unreachable!()
            };
            changed.margin_init += Decimal::ONE;
            assert_eq!(
                engine
                    .add_instrument(&InstrumentAny::OptionContract(changed))
                    .unwrap_err()
                    .to_string(),
                "Instrument AAPL-1000000-C145.OPRA is already registered with a different definition"
            );

            // Reset restores purged starting definitions, as without retirement, and
            // rebuilds the purged calls' engines from them.
            engine.reset().unwrap();

            for symbol in ["AAPL-1000000-C145.OPRA", "AAPL-1000000-C160.OPRA"] {
                let instrument_id = InstrumentId::from(symbol);
                assert!(
                    engine
                        .kernel()
                        .cache
                        .borrow()
                        .instrument(&instrument_id)
                        .is_some(),
                    "{symbol}"
                );
            }
        }
        ProbePurge::BeforeRedefinition | ProbePurge::BeforeCommand => {
            let expected_error = if purge == ProbePurge::BeforeRedefinition {
                missing.to_string()
            } else {
                format!("Simulation callback failure requires exchange reset: {missing}")
            };
            assert_eq!(run.error.as_deref(), Some(expected_error.as_str()));

            // The run matches the run without retirement until the failure, and nothing
            // runs after it: the replay aborts before later data, and a failed command
            // halts processing before the physically settled call's market order fills.
            let stopped = run.events.len();
            assert_eq!(run.events[..], expected_run.events[..stopped]);
            let next = &expected_run.events[stopped];

            if purge == ProbePurge::BeforeRedefinition {
                // Initialized events carry no venue timestamp
                let ts = expected_run.events[stopped..]
                    .iter()
                    .map(|event| event.split(' ').next().unwrap().parse::<u64>().unwrap())
                    .find(|ts| *ts != 0)
                    .unwrap();
                assert!(ts > PURGED_REDEFINITION_TS, "{next}");
            } else {
                // Immediate dispatch halts before the market order's submit is applied
                assert!(
                    next.contains("AAPL-DLV-C150.OPRA") && !next.contains("Initialized"),
                    "{next}"
                );
            }
        }
        ProbePurge::Nothing => unreachable!(),
    }
    engine.dispose();
}

fn expiring_option(symbol: &str, expiration_ns: u64) -> InstrumentAny {
    let mut option = option_contract_appl();
    option.id = InstrumentId::from(symbol);
    option.activation_ns = UnixNanos::default();
    option.expiration_ns = UnixNanos::from(expiration_ns);
    InstrumentAny::OptionContract(option)
}

// A cached spread on a retired leg is quoted, and the strategy trades it on the quote,
// submitting an order list first when `list` is set.
#[rstest]
fn test_spread_with_a_retired_leg_is_never_traded(#[values(false, true)] list: bool) {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(Venue::from("BINANCE"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1_000_000 USDT")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .retire_expired_instruments(true)
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();

    // The early option retires on the late option's expiry timer
    let perpetual = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let early = expiring_option("EARLY.BINANCE", 10);
    let late = expiring_option("LATE.BINANCE", 20);
    let last = expiring_option("LAST.BINANCE", 30);
    for instrument in [&early, &perpetual, &late, &last] {
        engine.add_instrument(instrument).unwrap();
    }
    let quote = |ts: u64| {
        Data::Quote(QuoteTick::new(
            perpetual.id(),
            Price::from("1000.00"),
            Price::from("1001.00"),
            Quantity::from("1.000"),
            Quantity::from("1.000"),
            ts.into(),
            ts.into(),
        ))
    };
    engine
        .add_data(vec![quote(25), quote(35)], None, true, true)
        .unwrap();
    let mut spread = option_spread();
    spread.id = new_generic_spread_id(&[(early.id(), 1), (perpetual.id(), -1)]).unwrap();
    let spread = InstrumentAny::OptionSpread(spread);
    engine
        .kernel()
        .cache()
        .borrow_mut()
        .add_instrument(spread.clone())
        .unwrap();
    engine
        .add_data(vec![rolling_book_quote(spread.id(), 30)], None, true, true)
        .unwrap();
    let actions = if list {
        vec![(30.into(), ProbeAction::Bracket(spread.id()))]
    } else {
        vec![]
    };
    engine
        .add_strategy(RetirementProbeStrategy::new(
            vec![spread.id()],
            actions,
            engine.kernel().cache(),
            Rc::new(RefCell::new(Vec::new())),
        ))
        .unwrap();

    let error = engine
        .run(None, None, None, false)
        .err()
        .map(|e| format!("{e:#}"));

    assert_eq!(
        error,
        Some(format!(
            "Simulation callback failure requires exchange reset: Cannot trade spread {}: its leg EARLY.BINANCE is retired",
            spread.id()
        ))
    );
    engine.dispose();
}
