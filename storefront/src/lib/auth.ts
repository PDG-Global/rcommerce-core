import { useEffect, useState } from 'react';
import type { Customer } from '../lib/types';
import { apiFetchAuthenticated, apiFetchJson, clearAuth, getRefreshToken, scheduleTokenRefresh } from '../lib/api';

export function useAuth() {
  const [customer, setCustomer] = useState<Customer | null>(null);
  const [loading, setLoading] = useState(true);

  useEffect(() => {
    let cancelled = false;
    apiFetchAuthenticated<{ customer: Customer; addresses: any[] }>('/customers/me')
      .then((data) => {
        if (!cancelled) setCustomer({ ...data.customer, addresses: data.addresses });
      })
      .catch(() => {
        if (!cancelled) setCustomer(null);
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    scheduleTokenRefresh();
    return () => {
      cancelled = true;
    };
  }, []);

  const logout = () => {
    const finish = () => {
      clearAuth();
      window.location.href = '/account/logout';
    };
    // End the server session too, so the refresh token dies immediately;
    // best-effort — local sign-out must work even if the API is unreachable.
    const refreshToken = getRefreshToken();
    if (refreshToken) {
      apiFetchJson('/auth/logout', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ refresh_token: refreshToken }),
      })
        .catch(() => {})
        .finally(finish);
    } else {
      finish();
    }
  };

  return { customer, loading, isAuthenticated: !!customer, logout };
}
