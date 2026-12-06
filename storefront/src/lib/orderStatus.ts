/** Badge classes for an order status (shared by the order list and page). */
export function statusBadgeClass(status: string): string {
  const s = (status || '').toLowerCase();
  if (s === 'completed' || s === 'paid' || s === 'delivered') return 'bg-emerald-50 text-emerald-700 border-emerald-200';
  if (s === 'processing' || s === 'confirmed') return 'bg-blue-50 text-blue-700 border-blue-200';
  if (s === 'pending') return 'bg-amber-50 text-amber-700 border-amber-200';
  if (s === 'cancelled' || s === 'refunded' || s === 'failed') return 'bg-red-50 text-red-700 border-red-200';
  return 'bg-rcommerce-100 text-rcommerce-700 border-rcommerce-200';
}
