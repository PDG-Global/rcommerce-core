// Mirrors crates/rcommerce-core/src/order/lifecycle.rs (OrderStatus::can_transition_to),
// minus Cancelled and Refunded: those only go through Cancel order and Refund,
// which put stock back and move money. Keep this table in step with the Rust one.
export type StatusKey =
  | 'pending' | 'confirmed' | 'processing' | 'on_hold' | 'shipped' | 'delivered' | 'completed' | 'cancelled' | 'refunded';

const MOVES: Record<string, StatusKey[]> = {
  pending: ['confirmed'],
  confirmed: ['processing'],
  processing: ['shipped', 'on_hold'],
  on_hold: ['processing'],
  shipped: ['delivered'],
  delivered: ['completed'],
  completed: [],
  cancelled: [],
  refunded: [],
};

export function allowedMoves(from: string): StatusKey[] {
  return MOVES[from] ?? [];
}

/** Pending to Confirmed accepts an unpaid order, so it needs a note and a re-confirm. */
export function isUnpaidConfirm(from: string, to: string): boolean {
  return from === 'pending' && to === 'confirmed';
}

export function canCancel(status: string): boolean {
  return ['pending', 'confirmed', 'processing', 'on_hold'].includes(status);
}

export function moveLabel(from: string, to: string): string {
  if (isUnpaidConfirm(from, to)) return 'Confirm without payment';
  const t = to.replace(/_/g, ' ');
  return t.charAt(0).toUpperCase() + t.slice(1);
}
