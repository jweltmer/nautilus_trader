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
