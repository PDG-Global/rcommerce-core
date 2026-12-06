import { useEffect, useState } from 'react';
import type { Order } from '../lib/types';
import { apiFetchAuthenticated, getAuthToken, getRefreshToken, clearAuth } from '../lib/api';
import { formatDate } from '../lib/date';
import { visibleItemCount } from '../lib/bundles';
import { statusBadgeClass } from '../lib/orderStatus';

export const ORDERS_PER_PAGE = 10;

interface Props {
  page: number;
  onPageChange: (page: number) => void;
  onTotal?: (total: number) => void;
}

interface OrderList {
  orders: Order[];
  meta?: { total?: number; page?: number; per_page?: number };
}

/// Pages from the API when it honours `per_page`; an API that ignores the
/// paging parameters returns its whole (capped) list, which is paged here.
function pageOf(data: OrderList, page: number): { orders: Order[]; total: number } {
  const meta = data.meta;
  if (meta?.per_page === ORDERS_PER_PAGE && typeof meta.total === 'number') {
    return { orders: data.orders, total: meta.total };
  }
  const start = (page - 1) * ORDERS_PER_PAGE;
  return { orders: data.orders.slice(start, start + ORDERS_PER_PAGE), total: data.orders.length };
}

export default function OrderHistory({ page, onPageChange, onTotal }: Props) {
  const [orders, setOrders] = useState<Order[]>([]);
  const [total, setTotal] = useState(0);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (!getAuthToken() && !getRefreshToken()) {
      window.location.href = '/account';
      return;
    }
    setLoading(true);
    setError(null);
    apiFetchAuthenticated<OrderList>(`/orders?page=${page}&per_page=${ORDERS_PER_PAGE}`)
      .then((data) => {
        const result = pageOf(data, page);
        setOrders(result.orders);
        setTotal(result.total);
        onTotal?.(result.total);
      })
      .catch((e: any) => {
        if (e.status === 401 || e.status === 403) {
          clearAuth();
          window.location.href = '/account';
          return;
        }
        setError(e.message || 'Failed to load orders');
      })
      .finally(() => setLoading(false));
  }, [page]);

  if (loading) return <p className="text-rcommerce-600">Loading orders...</p>;
  if (error) {
    return <p className="text-rcommerce-danger">{error}</p>;
  }

  const pages = Math.max(1, Math.ceil(total / ORDERS_PER_PAGE));
  if (total === 0 || (orders.length === 0 && page === 1)) {
    return (
      <div className="py-6 text-center">
        <p className="text-rcommerce-600">You haven't placed any orders yet.</p>
        <a href="/products" className="mt-3 inline-block text-sm text-rcommerce-accent hover:underline">
          Start shopping →
        </a>
      </div>
    );
  }
  if (orders.length === 0) {
    return (
      <div className="py-6 text-center">
        <p className="text-rcommerce-600">There are no orders on this page.</p>
        <button type="button" onClick={() => onPageChange(1)} className="mt-3 text-sm text-rcommerce-accent hover:underline">
          Back to the first page
        </button>
      </div>
    );
  }

  const first = (page - 1) * ORDERS_PER_PAGE + 1;
  const last = first + orders.length - 1;

  return (
    <div>
      <div className="hidden sm:grid grid-cols-[1.2fr_1fr_1fr_1fr_1.5rem] pb-2.5 text-xs uppercase tracking-widest text-rcommerce-500 border-b border-rcommerce-200">
        <span>Order</span>
        <span>Placed</span>
        <span>Status</span>
        <span className="text-right">Total</span>
        <span />
      </div>
      <div className="divide-y divide-rcommerce-200 border-b border-rcommerce-200">
        {orders.map((order) => {
          const count = visibleItemCount(order.items);
          return (
            <a
              key={order.id}
              href={`/orders/${order.id}`}
              className="grid grid-cols-[1fr_auto] sm:grid-cols-[1.2fr_1fr_1fr_1fr_1.5rem] items-center gap-x-4 gap-y-1 py-4 group"
            >
              <span>
                <span className="block font-semibold text-rcommerce-900 group-hover:text-rcommerce-accent transition-colors">
                  {order.order_number}
                </span>
                <span className="block text-sm text-rcommerce-500">
                  {count} {count === 1 ? 'item' : 'items'}
                </span>
              </span>
              <span className="text-sm text-rcommerce-600 order-3 sm:order-none">{formatDate(order.created_at)}</span>
              <span className="order-4 sm:order-none justify-self-end sm:justify-self-start">
                <span className={`inline-block px-2 py-0.5 text-xs border capitalize ${statusBadgeClass(order.status)}`}>
                  {order.status}
                </span>
              </span>
              <span className="text-right font-semibold text-rcommerce-900 order-2 sm:order-none">
                {order.currency} {parseFloat(order.total).toFixed(2)}
              </span>
              <span className="hidden sm:block text-right text-rcommerce-500" aria-hidden="true">›</span>
            </a>
          );
        })}
      </div>
      {pages > 1 && (
        <nav aria-label="Order pages" className="mt-5 flex flex-col sm:flex-row sm:items-center sm:justify-between gap-3">
          <p className="text-sm text-rcommerce-500">
            Showing {first}–{last} of {total} orders
          </p>
          <div className="flex flex-wrap gap-1.5">
            <PageButton disabled={page <= 1} onClick={() => onPageChange(page - 1)}>‹ Previous</PageButton>
            {pageList(page, pages).map((n, i) =>
              n === null ? (
                <span key={`gap-${i}`} className="px-1 self-center text-rcommerce-400">…</span>
              ) : (
                <PageButton key={n} current={n === page} onClick={() => onPageChange(n)}>{n}</PageButton>
              ),
            )}
            <PageButton disabled={page >= pages} onClick={() => onPageChange(page + 1)}>Next ›</PageButton>
          </div>
        </nav>
      )}
    </div>
  );
}

/// Page numbers to show: all of them up to 7, otherwise the first, the last
/// and the current page with its neighbours, with gaps (null) between.
function pageList(page: number, pages: number): (number | null)[] {
  if (pages <= 7) return Array.from({ length: pages }, (_, i) => i + 1);
  const keep = new Set([1, pages, page - 1, page, page + 1]);
  const out: (number | null)[] = [];
  for (let n = 1; n <= pages; n++) {
    if (keep.has(n)) out.push(n);
    else if (out[out.length - 1] !== null) out.push(null);
  }
  return out;
}

function PageButton({ children, current, disabled, onClick }: { children: React.ReactNode; current?: boolean; disabled?: boolean; onClick: () => void }) {
  return (
    <button
      type="button"
      onClick={onClick}
      disabled={disabled || current}
      aria-current={current ? 'page' : undefined}
      className={`min-w-[2.125rem] h-[2.125rem] px-2.5 text-sm border transition-colors ${
        current
          ? 'bg-rcommerce-900 text-white border-rcommerce-900'
          : disabled
            ? 'text-rcommerce-300 border-rcommerce-200 cursor-default'
            : 'text-rcommerce-900 border-rcommerce-300 hover:border-rcommerce-900'
      }`}
    >
      {children}
    </button>
  );
}
