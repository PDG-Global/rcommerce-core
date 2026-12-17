// Copyright (C) 2026 PDG Global Limited (Hong Kong)
// SPDX-License-Identifier: AGPL-3.0-or-later
//
// This file is part of rCommerce.
//
// rCommerce is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published
// by the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// rCommerce is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with rCommerce.  If not, see <https://www.gnu.org/licenses/>.

use chrono::{DateTime, Utc};
use uuid::Uuid;

/// Stock reservation for an order
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct StockReservation {
    pub id: Uuid,
    pub product_id: Uuid,
    pub variant_id: Option<Uuid>,
    pub location_id: Uuid,
    pub order_id: Option<Uuid>,
    pub quantity: i32,
    pub status: ReservationStatus,
    pub expires_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

impl StockReservation {
    pub fn new(
        product_id: Uuid,
        variant_id: Option<Uuid>,
        location_id: Uuid,
        order_id: Option<Uuid>,
        quantity: i32,
        expires_at: DateTime<Utc>,
    ) -> Self {
        Self {
            id: Uuid::new_v4(),
            product_id,
            variant_id,
            location_id,
            order_id,
            quantity,
            status: ReservationStatus::Active,
            expires_at,
            created_at: Utc::now(),
        }
    }
}

/// Reservation status
#[derive(Debug, Clone, Copy, PartialEq, sqlx::Type, Default)]
#[sqlx(type_name = "reservation_status", rename_all = "snake_case")]
pub enum ReservationStatus {
    #[default]
    Active,
    Committed,
    Released,
    Expired,
    /// Fulfillment ended the claim: the goods shipped, so `reserved_quantity`
    /// was decremented (available unchanged). Excluded from the committed sum.
    Fulfilled,
}

/// Reservation query parameters
#[derive(Debug, Clone, Default)]
pub struct ReservationFilter {
    pub product_id: Option<Uuid>,
    pub order_id: Option<Uuid>,
    pub status: Option<ReservationStatus>,
    pub expired_only: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_reservation_creation() {
        let product_id = Uuid::new_v4();
        let location_id = Uuid::new_v4();
        let order_id = Some(Uuid::new_v4());
        let expires_at = Utc::now() + chrono::Duration::minutes(30);

        let reservation =
            StockReservation::new(product_id, None, location_id, order_id, 5, expires_at);

        assert_eq!(reservation.product_id, product_id);
        assert_eq!(reservation.quantity, 5);
        assert_eq!(reservation.status, ReservationStatus::Active);
    }
}
