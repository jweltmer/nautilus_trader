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

//! Precision checks a matching engine applies to market data before processing it.

use nautilus_model::{
    data::{OrderBookDelta, OrderBookDepth},
    enums::BookAction,
    identifiers::InstrumentId,
};

/// An instrument's price and size precision, which market data for it must match.
///
/// These checks depend only on the instrument definition, not on the order book, so they can
/// run without a matching engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataPrecision {
    /// The instrument the data is for.
    pub instrument_id: InstrumentId,
    /// The instrument's price precision.
    pub price_precision: u8,
    /// The instrument's size precision.
    pub size_precision: u8,
}

impl DataPrecision {
    /// Checks a price precision.
    ///
    /// # Errors
    ///
    /// Returns an error if `actual` differs from the instrument's price precision.
    pub(crate) fn check_price(&self, actual: u8, field: &str) -> anyhow::Result<()> {
        Self::check(actual, self.price_precision, field, self.instrument_id)
    }

    /// Checks a size precision.
    ///
    /// # Errors
    ///
    /// Returns an error if `actual` differs from the instrument's size precision.
    pub(crate) fn check_size(&self, actual: u8, field: &str) -> anyhow::Result<()> {
        Self::check(actual, self.size_precision, field, self.instrument_id)
    }

    /// Checks the order of each `Add` and `Update` delta, the actions that carry one.
    ///
    /// # Errors
    ///
    /// Returns an error if a delta's price or size precision differs, naming the first.
    pub fn check_deltas<'a>(
        &self,
        deltas: impl IntoIterator<Item = &'a OrderBookDelta>,
    ) -> anyhow::Result<()> {
        for delta in deltas {
            if matches!(delta.action, BookAction::Add | BookAction::Update) {
                self.check_price(delta.order.price.precision, "delta order price")?;
                self.check_size(delta.order.size.precision, "delta order size")?;
            }
        }

        Ok(())
    }

    /// Checks every non-padding level of a depth snapshot, bids first.
    ///
    /// # Errors
    ///
    /// Returns an error if a level's price or size precision differs, naming the first.
    pub fn check_depth(&self, depth: &OrderBookDepth) -> anyhow::Result<()> {
        for (orders, price_field, size_field) in [
            (&depth.bids, "bid price", "bid size"),
            (&depth.asks, "ask price", "ask size"),
        ] {
            for order in orders {
                if order.side.is_none() || !order.size.is_positive() {
                    continue;
                }

                self.check_price(order.price.precision, price_field)?;
                self.check_size(order.size.precision, size_field)?;
            }
        }

        Ok(())
    }

    fn check(
        actual: u8,
        expected: u8,
        field: &str,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<()> {
        if actual != expected {
            anyhow::bail!(
                "Invalid {field} precision {actual}, expected {expected} for {instrument_id}"
            );
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use nautilus_core::UnixNanos;
    use nautilus_model::{
        data::{BookOrder, DEPTH10_LEN, NULL_ORDER},
        enums::OrderSide,
        types::{Price, Quantity},
    };
    use rstest::rstest;

    use super::*;

    fn precision() -> DataPrecision {
        DataPrecision {
            instrument_id: InstrumentId::from("TEST.SIM"),
            price_precision: 2,
            size_precision: 1,
        }
    }

    fn order(side: Option<OrderSide>, price: &str, size: &str) -> BookOrder {
        BookOrder::new(side, Price::from(price), Quantity::from(size), 1)
    }

    fn delta(action: BookAction, order: BookOrder) -> OrderBookDelta {
        OrderBookDelta::new_checked(
            precision().instrument_id,
            action,
            order,
            0,
            0,
            UnixNanos::default(),
            UnixNanos::default(),
        )
        .unwrap()
    }

    #[rstest]
    #[case::add(BookAction::Add, "1.00", "1.0", None)]
    #[case::update(BookAction::Update, "1.00", "1.0", None)]
    #[case::add_price(
        BookAction::Add,
        "1.000",
        "1.0",
        Some("Invalid delta order price precision 3, expected 2 for TEST.SIM")
    )]
    #[case::update_size(
        BookAction::Update,
        "1.00",
        "1",
        Some("Invalid delta order size precision 0, expected 1 for TEST.SIM")
    )]
    #[case::delete_is_not_checked(BookAction::Delete, "1.000", "1", None)]
    fn test_check_deltas(
        #[case] action: BookAction,
        #[case] price: &str,
        #[case] size: &str,
        #[case] expected: Option<&str>,
    ) {
        let delta = delta(action, order(Some(OrderSide::Buy), price, size));

        let result = precision().check_deltas([&delta]);

        assert_eq!(result.err().map(|e| e.to_string()).as_deref(), expected);
    }

    #[rstest]
    fn test_check_deltas_skips_clear_and_names_the_first_mismatch() {
        let deltas = [
            OrderBookDelta::clear(precision().instrument_id, 0, 0.into(), 0.into()),
            delta(BookAction::Add, order(Some(OrderSide::Buy), "1.00", "1.0")),
            delta(BookAction::Add, order(Some(OrderSide::Buy), "1.00", "1")),
            delta(BookAction::Add, order(Some(OrderSide::Buy), "1.000", "1.0")),
        ];

        let result = precision().check_deltas(&deltas);

        assert_eq!(
            result.unwrap_err().to_string(),
            "Invalid delta order size precision 0, expected 1 for TEST.SIM"
        );
    }

    fn depth(bids: [BookOrder; DEPTH10_LEN], asks: [BookOrder; DEPTH10_LEN]) -> OrderBookDepth {
        OrderBookDepth::new(
            precision().instrument_id,
            bids,
            asks,
            [1; DEPTH10_LEN],
            [1; DEPTH10_LEN],
            0,
            0,
            UnixNanos::default(),
            UnixNanos::default(),
        )
    }

    #[rstest]
    #[case::valid(order(Some(OrderSide::Sell), "1.01", "1.0"), None)]
    #[case::padding_without_side(order(None, "1.010", "1"), None)]
    #[case::padding_without_size(order(Some(OrderSide::Sell), "1.010", "0"), None)]
    #[case::null_padding(NULL_ORDER, None)]
    #[case::ask_price(
        order(Some(OrderSide::Sell), "1.010", "1.0"),
        Some("Invalid ask price precision 3, expected 2 for TEST.SIM")
    )]
    #[case::ask_size(
        order(Some(OrderSide::Sell), "1.01", "1"),
        Some("Invalid ask size precision 0, expected 1 for TEST.SIM")
    )]
    fn test_check_depth_last_ask_level(
        #[case] last_ask: BookOrder,
        #[case] expected: Option<&str>,
    ) {
        let bid = order(Some(OrderSide::Buy), "1.00", "1.0");
        let ask = order(Some(OrderSide::Sell), "1.01", "1.0");
        let mut depth = depth([bid; DEPTH10_LEN], [ask; DEPTH10_LEN]);
        // Pushed directly, as the depth constructors drop padding levels
        depth.asks.push(last_ask);
        depth.ask_counts.push(1);

        let result = precision().check_depth(&depth);

        assert_eq!(result.err().map(|e| e.to_string()).as_deref(), expected);
    }

    #[rstest]
    fn test_check_depth_names_bids_first() {
        let mut bids = [order(Some(OrderSide::Buy), "1.00", "1.0"); DEPTH10_LEN];
        bids[DEPTH10_LEN - 1] = order(Some(OrderSide::Buy), "1.00", "1");
        let asks = [order(Some(OrderSide::Sell), "1.010", "1.0"); DEPTH10_LEN];

        let result = precision().check_depth(&depth(bids, asks));

        assert_eq!(
            result.unwrap_err().to_string(),
            "Invalid bid size precision 0, expected 1 for TEST.SIM"
        );
    }
}
