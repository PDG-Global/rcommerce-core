import { useEffect, useRef, useState } from 'react';
import type { Review, ReviewSummary, ReviewableOrder, ReviewableOrdersResponse } from '../lib/types';
import { apiFetch, apiFetchAuthenticated, ApiError } from '../lib/api';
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
  const [eligibleLoadFailed, setEligibleLoadFailed] = useState(false);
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
      setEligibleLoadFailed(false);
      setEligibleOrders(data.orders);
      if (data.orders.length >= 1) {
        const newest = data.orders.reduce((a, b) => (a.created_at >= b.created_at ? a : b));
        setSelectedOrderId(newest.id);
      } else {
        setSelectedOrderId('');
      }
    } catch {
      setEligibleLoadFailed(true);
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
      if (err instanceof ApiError && err.status === 429) {
        setError("You've sent several reviews just now. Please try again in an hour.");
      } else if (
        err instanceof ApiError &&
        (err.status === 403 || /already/i.test(err.message))
      ) {
        setError("This order can't be reviewed any more. Refresh the page to see your orders.");
      } else {
        setError('Something went wrong. Please try again.');
      }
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
                Log in to write a review
              </a>
            </div>
          ) : eligibleOrders === null ? (
            <p class="text-sm text-[var(--color-secondary)]">Loading...</p>
          ) : eligibleLoadFailed ? (
            <p class="text-sm text-[var(--color-secondary)]">
              Couldn't load your orders, try again.
            </p>
          ) : (
            <div>
              {success && (
                <div class="border-l-4 border-green-600 bg-white rounded-[var(--radius)] p-3 mb-4">
                  <p class="text-sm">{success}</p>
                  {eligibleOrders.length > 0 && (
                    <p class="text-sm text-[var(--color-secondary)] mt-1">
                      Have another order with this product? You can review that one too.
                    </p>
                  )}
                </div>
              )}
              {eligibleOrders.length === 0 && !success ? (
                <div>
                  <p class="text-sm text-[var(--color-secondary)]">
                    You can review this product once an order with it has shipped.
                  </p>
                  <p class="text-sm text-[var(--color-secondary)] mt-2">
                    Already reviewed it? Each order can be reviewed once.
                  </p>
                </div>
              ) : eligibleOrders.length > 0 ? (
                <form onSubmit={handleSubmit} class="space-y-4">
                  {eligibleOrders.length === 1 ? (
                    <p class="text-sm text-[var(--color-secondary)]">
                      Reviewing order {eligibleOrders[0].order_number}, ordered {formatDate(eligibleOrders[0].created_at)}
                    </p>
                  ) : (
                    <div>
                      <label class="block text-sm font-medium mb-1" htmlFor="review-order">
                        Which order? <span class="text-red-600">*</span>
                      </label>
                      <select
                        id="review-order"
                        value={selectedOrderId}
                        onChange={(e) => setSelectedOrderId((e.target as HTMLSelectElement).value)}
                        class="w-full border border-[var(--color-border)] rounded-[var(--radius)] px-3 py-2 text-sm bg-[var(--color-surface)]"
                        required
                      >
                        {eligibleOrders.map((o) => (
                          <option key={o.id} value={o.id}>
                            {o.order_number} · ordered {formatDate(o.created_at)}
                          </option>
                        ))}
                      </select>
                    </div>
                  )}

                  <div>
                    <label class="block text-sm font-medium mb-1">
                      Your rating <span class="text-red-600">*</span>
                    </label>
                    <Stars value={rating} onChange={setRating} />
                  </div>

                  <div>
                    <label class="block text-sm font-medium mb-1" htmlFor="review-title">Review title (optional)</label>
                    <input
                      id="review-title"
                      type="text"
                      value={title}
                      onInput={(e) => setTitle((e.target as HTMLInputElement).value)}
                      maxLength={200}
                      placeholder="Sum it up"
                      class="w-full border border-[var(--color-border)] rounded-[var(--radius)] px-3 py-2 text-sm"
                    />
                  </div>

                  <div>
                    <label class="block text-sm font-medium mb-1" htmlFor="review-content">
                      Your review <span class="text-red-600">*</span>
                    </label>
                    <textarea
                      id="review-content"
                      value={content}
                      onInput={(e) => setContent((e.target as HTMLTextAreaElement).value)}
                      rows={4}
                      maxLength={5000}
                      placeholder="What do you like about it?"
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
              ) : null}
            </div>
          )}
        </div>
      </div>
    </section>
  );
}
