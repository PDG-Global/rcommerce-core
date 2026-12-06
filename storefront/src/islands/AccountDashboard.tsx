import { useEffect, useState } from 'react';
import type { Customer, Address } from '../lib/types';
import AddressManager from './AddressManager';
import OrderHistory from './OrderHistory';
import AccountProfile from './AccountProfile';
import LoginForm from './LoginForm';
import { apiFetchAuthenticated, clearAuth, getAuthToken, getRefreshToken } from '../lib/api';

type Tab = 'orders' | 'addresses' | 'profile';
const TABS: { id: Tab; label: string }[] = [
  { id: 'orders', label: 'Orders' },
  { id: 'addresses', label: 'Addresses' },
  { id: 'profile', label: 'Profile' },
];

/// The tab and order page live in the URL (?tab=orders&page=2), so Back from
/// an order returns to the same place.
function readLocation(): { tab: Tab; page: number } {
  const params = new URLSearchParams(window.location.search);
  const tab = TABS.some((t) => t.id === params.get('tab')) ? (params.get('tab') as Tab) : 'orders';
  const page = Math.max(1, parseInt(params.get('page') || '1', 10) || 1);
  return { tab, page };
}

function writeLocation(tab: Tab, page: number) {
  const params = new URLSearchParams(window.location.search);
  params.set('tab', tab);
  if (tab === 'orders' && page > 1) params.set('page', String(page));
  else params.delete('page');
  history.pushState(null, '', `${window.location.pathname}?${params.toString()}`);
}

export default function AccountDashboard() {
  // Starts at the default and reads the URL after mount, so the server
  // render and the first client render match (no hydration mismatch).
  const [{ tab, page }, setLocation] = useState<{ tab: Tab; page: number }>({ tab: 'orders', page: 1 });
  const [orderTotal, setOrderTotal] = useState<number | null>(null);

  useEffect(() => {
    setLocation(readLocation());
    const onPop = () => setLocation(readLocation());
    window.addEventListener('popstate', onPop);
    return () => window.removeEventListener('popstate', onPop);
  }, []);

  const go = (nextTab: Tab, nextPage = 1) => {
    writeLocation(nextTab, nextPage);
    setLocation({ tab: nextTab, page: nextPage });
    if (nextTab === 'orders' && nextPage !== page) window.scrollTo({ top: 0 });
  };

  const [customer, setCustomer] = useState<Customer | null>(null);
  const [addresses, setAddresses] = useState<Address[]>([]);
  const [loading, setLoading] = useState(true);
  const [unauthenticated, setUnauthenticated] = useState(false);

  const fetchProfile = () => {
    if (!getAuthToken() && !getRefreshToken()) {
      setUnauthenticated(true);
      setLoading(false);
      return;
    }
    // A refresh after a save keeps the tabs on screen; only the first load
    // shows the loading line.
    apiFetchAuthenticated<{ customer: Customer; addresses: Address[] }>('/customers/me')
      .then((data) => {
        setCustomer({ ...data.customer, addresses: data.addresses });
        setAddresses(data.addresses);
      })
      .catch((e: any) => {
        if (e.status === 401 || e.status === 403) {
          clearAuth();
          setUnauthenticated(true);
        }
      })
      .finally(() => setLoading(false));
  };

  useEffect(() => {
    fetchProfile();
  }, []);

  if (loading) {
    return <p className="font-serif italic text-xl text-rcommerce-500">Loading your account…</p>;
  }

  if (unauthenticated || !customer) {
    return (
      <div className="max-w-md mx-auto py-8">
        <div className="text-center mb-8">
          <p className="eyebrow text-xl">Welcome back</p>
          <h2 className="font-serif text-3xl font-semibold text-rcommerce-900 mt-1">Sign in to your account</h2>
          <p className="mt-2 text-sm text-rcommerce-600">
            New here?{' '}
            <a href="/account/register" className="text-rcommerce-accent hover:underline">Create an account</a>
          </p>
        </div>
        <LoginForm redirectTo="/account" />
      </div>
    );
  }

  const counts: Record<Tab, number | null> = { orders: orderTotal, addresses: addresses.length, profile: null };

  return (
    <div>
      <div className="flex items-end justify-between gap-4">
        <div>
          <p className="eyebrow text-xl">Welcome back,</p>
          <h1 className="font-serif text-4xl font-semibold text-rcommerce-900 mt-1">
            {customer.first_name || customer.email}
          </h1>
        </div>
        <button
          onClick={() => {
            clearAuth();
            window.location.href = '/account/logout';
          }}
          className="btn-secondary"
        >
          Sign Out
        </button>
      </div>

      <div role="tablist" aria-label="Account" className="flex gap-7 border-b border-rcommerce-200 mt-8 mb-6 overflow-x-auto">
        {TABS.map((t) => (
          <button
            key={t.id}
            type="button"
            role="tab"
            aria-selected={tab === t.id}
            onClick={() => go(t.id)}
            className={`pb-3 -mb-px border-b-2 whitespace-nowrap text-sm font-semibold uppercase tracking-widest transition-colors ${
              tab === t.id
                ? 'text-rcommerce-900 border-rcommerce-accent'
                : 'text-rcommerce-500 border-transparent hover:text-rcommerce-900'
            }`}
          >
            {t.label}
            {counts[t.id] !== null && (
              <span className="ml-1.5 font-normal tracking-normal text-rcommerce-400">{counts[t.id]}</span>
            )}
          </button>
        ))}
      </div>

      <div role="tabpanel">
        {tab === 'orders' && (
          <OrderHistory page={page} onPageChange={(n) => go('orders', n)} onTotal={setOrderTotal} />
        )}
        {tab === 'addresses' && <AddressManager addresses={addresses} onUpdated={fetchProfile} />}
        {tab === 'profile' && <AccountProfile customer={customer} onUpdated={fetchProfile} />}
      </div>
    </div>
  );
}
