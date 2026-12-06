import { useEffect, useRef, useState } from 'react';
import type { Review, ReviewSummary, ReviewableOrder, ReviewableOrdersResponse } from '../lib/types';
import { apiFetch, apiFetchAuthenticated } from '../lib/api';
import { useAuth } from '../lib/auth';
import { formatDate } from '../lib/date';

function Stars({ value, onChange }: { value: number; onChange?: (v: number) => void }) {
  return (
    <span class="flex gap-0.5" role={onChange ? 'radiogroup' : 'img'} aria-label={onChange ? 'Rating' : `${value} out of 5 stars`}>
      {[1, 2, 3, 4, 5].map((n) => (
        <button
          key={n}
          type={onChange ? 'button' : undefined}
          disabled={!onChange}
          onClick={() => onChange?.(n)}
          class={`text-lg leading-none ${n <= value ? 'text-[var(--color-primary)]' : 'text-[var(--color-secondary)]'} ${onChange ? 'cursor-pointer' : 'cursor-default'}`}
          aria-checked={onChange ? n === value : undefined}
          role={onChange ? 'radio' : undefined}
          aria-label={onChange ? `${n} star${n > 1 ? 's' : ''}` : undefined}
          tabIndex={onChange ? undefined : -1}
        >
          {n <= value ? '★' : '☆'}
        </button>
      ))}
    </span>
  );
}

function ReviewCard({ review }: { review: Review }) {
  return (
    <div class="border-b border-[var(--color-border)] py-4 last:border-0">
      <div class="flex items-center gap-2 mb-1">
        <Stars value={review.rating} />
        <span class="text-sm font-medium">{review.author_name}</span>
      </div>
      {review.title && <p class="text-sm font-medium mb-1">{review.title}</p>}
      <p class="text-sm text-[var(--color-secondary)]">{review.content}</p>
      <p class="text-xs text-[var(--color-secondary)] mt-1">{formatDate(review.created_at)}</p>
    </div>
  );
}

export default function ProductReviews({ productId }: { productId: string }) {
  const { isAuthenticated: authed, loading: authLoading } = useAuth();
  const [summary, setSummary] = useState<ReviewSummary | null>(null);
  const [eligibleOrders, setEligibleOrders] = useState<ReviewableOrder[] | null>(null);
  const [selectedOrderId, setSelectedOrderId] = useState<string>('');
  const [loading, setLoading] = useState(false);
  const [rating, setRating] = useState(0);
  const [title, setTitle] = useState('');
  const [content, setContent] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState('');
  const [success, setSuccess] = useState('');
  const hasFetched = useRef(false);
  const hasFetchedEligible = useRef(false);
  const sectionRef = useRef<HTMLDivElement>(null);

  async function refresh() {
    try {
      const data = await apiFetch<ReviewSummary>(`/products/${productId}/reviews`);
      setSummary(data);
    } catch {
      // Reviews are optional - don't break the page
    }
    setLoading(false);
  }

  async function refreshEligible() {
    try {
      const data = await apiFetchAuthenticated<ReviewableOrdersResponse>(
        `/products/${productId}/reviewable-orders`,
      );
      setEligibleOrders(data.orders);
      if (data.orders.length === 1) setSelectedOrderId(data.orders[0].id);
    } catch {
      setEligibleOrders([]);
    }
  }

  useEffect(() => {
    const el = sectionRef.current;
    if (!el || hasFetched.current) return;
    const observer = new IntersectionObserver(
      (entries) => {
        if (entries[0].isIntersecting && !hasFetched.current) {
          hasFetched.current = true;
          setLoading(true);
          refresh();
        }
      },
      { rootMargin: '200px' }
    );
    observer.observe(el);
    return () => observer.disconnect();
  }, [productId]);

  useEffect(() => {
    if (!authLoading && authed && !hasFetchedEligible.current) {
      hasFetchedEligible.current = true;
      refreshEligible();
    }
  }, [authed, productId]);

  async function handleSubmit(e: Event) {
    e.preventDefault();
    setError('');
    if (!selectedOrderId || rating === 0 || !content.trim()) return;

    setSubmitting(true);
    try {
      await apiFetchAuthenticated(`/products/${productId}/reviews`, {
        method: 'POST',
        body: JSON.stringify({
          order_id: selectedOrderId,
          rating,
          title: title.trim() || undefined,
          content: content.trim(),
        }),
      });
      setSuccess('Thanks, your review is in. It will appear here once it has been checked.');
      setRating(0);
      setTitle('');
      setContent('');
      setSelectedOrderId('');
      await refreshEligible();
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Failed to submit review');
    } finally {
      setSubmitting(false);
    }
  }

  return (
    <section ref={sectionRef} class="mt-12" aria-label="Customer reviews">
      <h2 class="text-xl font-bold mb-4">
        Reviews
        {summary && summary.total_reviews > 0 && (
          <span class="text-[var(--color-secondary)] font-normal text-base ml-2">
            {summary.average_rating.toFixed(1)} ★ ({summary.total_reviews})
          </span>
        )}
      </h2>

      <div class="grid grid-cols-1 md:grid-cols-[1fr_300px] gap-8">
        <div>
          {loading && !summary ? (
            <p class="text-sm text-[var(--color-secondary)] py-4">Loading reviews...</p>
          ) : !summary || summary.reviews.length === 0 ? (
            <p class="text-sm text-[var(--color-secondary)] py-4">
              No reviews yet.
            </p>
          ) : (
            <div>
              {summary.reviews.map((r) => (
                <ReviewCard key={r.id} review={r} />
              ))}
            </div>
          )}
        </div>

        <div class="bg-[var(--color-surface-alt)] rounded-[var(--radius)] p-5 h-fit">
          {authLoading ? (
            <p class="text-sm text-[var(--color-secondary)]">Loading...</p>
          ) : !authed ? (
            <div>
              <p class="text-sm text-[var(--color-secondary)]">
                Reviews come from customers who bought this product.
              </p>
              <a
                href="/account/login"
                class="mt-3 block text-center bg-[var(--color-primary)] text-[var(--color-on-primary)] rounded-[var(--radius)] px-4 py-2 text-sm font-semibold hover:opacity-90 transition-opacity"
              >
                Log in to see your orders
              </a>
            </div>
          ) : eligibleOrders === null ? (
            <p class="text-sm text-[var(--color-secondary)]">Loading...</p>
          ) : (
            <div>
              {success && (
                <p class="text-sm text-[var(--color-primary)] mb-4">{success}</p>
              )}
              {eligibleOrders.length === 0 ? (
                <p class="text-sm text-[var(--color-secondary)]">
                  You can review this product once an order with it has shipped.
                </p>
              ) : (
                <form onSubmit={handleSubmit} class="space-y-4">
                  <h3 class="font-semibold text-base">Write a review</h3>

                  {eligibleOrders.length === 1 ? (
                    <p class="text-sm text-[var(--color-secondary)]">
                      Your order {eligibleOrders[0].order_number} from {formatDate(eligibleOrders[0].created_at)}
                    </p>
                  ) : (
                    <div>
                      <label class="block text-sm font-medium mb-1" htmlFor="review-order">Order</label>
                      <select
                        id="review-order"
                        value={selectedOrderId}
                        onChange={(e) => setSelectedOrderId((e.target as HTMLSelectElement).value)}
                        class="w-full border border-[var(--color-border)] rounded-[var(--radius)] px-3 py-2 text-sm bg-[var(--color-surface)]"
                        required
                      >
                        <option value="">Choose an order...</option>
                        {eligibleOrders.map((o) => (
                          <option key={o.id} value={o.id}>
                            {o.order_number} — {formatDate(o.created_at)}
                          </option>
                        ))}
                      </select>
                    </div>
                  )}

                  <div>
                    <label class="block text-sm font-medium mb-1">Rating</label>
                    <Stars value={rating} onChange={setRating} />
                  </div>

                  <div>
                    <label class="block text-sm font-medium mb-1" htmlFor="review-title">Title (optional)</label>
                    <input
                      id="review-title"
                      type="text"
                      value={title}
                      onInput={(e) => setTitle((e.target as HTMLInputElement).value)}
                      maxLength={200}
                      class="w-full border border-[var(--color-border)] rounded-[var(--radius)] px-3 py-2 text-sm"
                    />
                  </div>

                  <div>
                    <label class="block text-sm font-medium mb-1" htmlFor="review-content">Review</label>
                    <textarea
                      id="review-content"
                      value={content}
                      onInput={(e) => setContent((e.target as HTMLTextAreaElement).value)}
                      rows={4}
                      maxLength={5000}
                      class="w-full border border-[var(--color-border)] rounded-[var(--radius)] px-3 py-2 text-sm resize-y"
                      required
                    />
                  </div>

                  {error && <p class="text-sm text-[var(--color-error)]" role="alert">{error}</p>}

                  <button
                    type="submit"
                    disabled={submitting || !selectedOrderId || rating === 0 || !content.trim()}
                    class="w-full bg-[var(--color-primary)] text-[var(--color-on-primary)] rounded-[var(--radius)] px-4 py-2 text-sm font-semibold hover:opacity-90 transition-opacity disabled:opacity-50 disabled:cursor-not-allowed"
                  >
                    {submitting ? 'Submitting...' : 'Submit review'}
                  </button>
                  <p class="text-xs text-[var(--color-secondary)]">
                    Reviews are checked before they appear.
                  </p>
                </form>
              )}
            </div>
          )}
        </div>
      </div>
    </section>
  );
}
