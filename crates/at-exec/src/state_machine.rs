//! Explicit order state machine.
//!
//! | from \ to        | Submitted | PartiallyFilled | Filled | Cancelled | Rejected | Expired |
//! |------------------|-----------|-----------------|--------|-----------|----------|---------|
//! | New              | yes       | no              | no     | yes       | yes      | yes     |
//! | Submitted        | no        | yes             | yes    | yes       | yes      | yes     |
//! | PartiallyFilled  | no        | yes (more fills)| yes    | yes       | no       | yes     |
//! | Filled/Cancelled/Rejected/Expired (terminal) | no | no | no | no | no | no |
//!
//! `New -> PartiallyFilled/Filled` is illegal: an order is `Submitted` first.

use at_core::OrderStatus;

/// An attempted transition not in the table.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("illegal order transition {from:?} -> {to:?}")]
pub struct IllegalTransition {
    /// Current status.
    pub from: OrderStatus,
    /// Requested status.
    pub to: OrderStatus,
}

/// Whether `from -> to` is in the transition table.
pub fn can_transition(from: OrderStatus, to: OrderStatus) -> bool {
    use OrderStatus::*;
    matches!(
        (from, to),
        (New, Submitted | Cancelled | Rejected | Expired)
            | (
                Submitted,
                PartiallyFilled | Filled | Cancelled | Rejected | Expired
            )
            | (
                PartiallyFilled,
                PartiallyFilled | Filled | Cancelled | Expired
            )
    )
}

/// Validate a transition and return the new status.
pub fn transition(from: OrderStatus, to: OrderStatus) -> Result<OrderStatus, IllegalTransition> {
    if can_transition(from, to) {
        Ok(to)
    } else {
        Err(IllegalTransition { from, to })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use OrderStatus::*;

    const ALL: [OrderStatus; 7] = [
        New,
        Submitted,
        PartiallyFilled,
        Filled,
        Cancelled,
        Rejected,
        Expired,
    ];

    #[test]
    fn terminal_states_have_no_exits() {
        for from in ALL.iter().filter(|s| s.is_terminal()) {
            for to in ALL {
                assert!(
                    !can_transition(*from, to),
                    "{from:?} -> {to:?} must be illegal"
                );
            }
        }
    }

    #[test]
    fn exact_table() {
        let legal: Vec<(OrderStatus, OrderStatus)> = vec![
            (New, Submitted),
            (New, Cancelled),
            (New, Rejected),
            (New, Expired),
            (Submitted, PartiallyFilled),
            (Submitted, Filled),
            (Submitted, Cancelled),
            (Submitted, Rejected),
            (Submitted, Expired),
            (PartiallyFilled, PartiallyFilled),
            (PartiallyFilled, Filled),
            (PartiallyFilled, Cancelled),
            (PartiallyFilled, Expired),
        ];
        for from in ALL {
            for to in ALL {
                assert_eq!(
                    can_transition(from, to),
                    legal.contains(&(from, to)),
                    "{from:?} -> {to:?}"
                );
            }
        }
    }

    #[test]
    fn transition_reports_error() {
        assert_eq!(
            transition(New, Filled),
            Err(IllegalTransition {
                from: New,
                to: Filled
            })
        );
        assert_eq!(transition(Submitted, Filled), Ok(Filled));
    }
}
