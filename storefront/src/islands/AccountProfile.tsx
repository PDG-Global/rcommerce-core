import { useState } from 'react';
import type { Customer } from '../lib/types';
import { apiFetch, apiFetchAuthenticated } from '../lib/api';

interface Props {
  customer: Customer;
  onUpdated: () => void;
}

export default function AccountProfile({ customer, onUpdated }: Props) {
  const [form, setForm] = useState({
    first_name: customer.first_name || '',
    last_name: customer.last_name || '',
    phone: customer.phone || '',
    accepts_marketing: !!customer.accepts_marketing,
  });
  const [saving, setSaving] = useState(false);
  const [saved, setSaved] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [linkSending, setLinkSending] = useState(false);
  const [linkSent, setLinkSent] = useState(false);
  const [linkError, setLinkError] = useState<string | null>(null);

  const update = (field: keyof typeof form, value: string | boolean) => {
    setSaved(false);
    setForm((prev) => ({ ...prev, [field]: value }));
  };

  const handleSave = async (e: React.FormEvent) => {
    e.preventDefault();
    const first = form.first_name.trim();
    const last = form.last_name.trim();
    if (!first || !last) {
      setError('Please enter your first and last name.');
      return;
    }
    setSaving(true);
    setError(null);
    setSaved(false);
    try {
      await apiFetchAuthenticated('/customers/me', {
        method: 'PUT',
        body: JSON.stringify({
          first_name: first,
          last_name: last,
          phone: form.phone.trim(),
          accepts_marketing: form.accepts_marketing,
        }),
      });
      setSaved(true);
      onUpdated();
    } catch (e: any) {
      setError(e.message || 'Failed to save your details');
    } finally {
      setSaving(false);
    }
  };

  const sendPasswordLink = async () => {
    setLinkSending(true);
    setLinkError(null);
    try {
      const res = await apiFetch('/auth/password-reset', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ email: customer.email }),
      });
      if (!res.ok) throw new Error('Failed to send the link');
      setLinkSent(true);
    } catch (e: any) {
      setLinkError(e.message || 'Failed to send the link');
    } finally {
      setLinkSending(false);
    }
  };

  const label = 'block text-xs font-semibold uppercase tracking-widest mb-2';

  return (
    <div className="space-y-5">
      <form onSubmit={handleSave} className="border border-rcommerce-200 p-6">
        <h3 className="text-lg font-semibold">Your details</h3>
        <div className="grid grid-cols-1 sm:grid-cols-2 gap-4 mt-4">
          <div>
            <label htmlFor="profile-first" className={label}>First name</label>
            <input id="profile-first" value={form.first_name} onChange={(e) => update('first_name', e.target.value)} required className="input" autoComplete="given-name" />
          </div>
          <div>
            <label htmlFor="profile-last" className={label}>Last name</label>
            <input id="profile-last" value={form.last_name} onChange={(e) => update('last_name', e.target.value)} required className="input" autoComplete="family-name" />
          </div>
          <div>
            <label htmlFor="profile-email" className={label}>Email</label>
            <input id="profile-email" value={customer.email} readOnly className="input bg-rcommerce-50 text-rcommerce-600" />
            <p className="text-sm text-rcommerce-500 mt-1.5">
              To change your email, <a href="/contact-us" className="underline decoration-rcommerce-accent underline-offset-4">contact us</a>.
            </p>
          </div>
          <div>
            <label htmlFor="profile-phone" className={label}>
              Phone <span className="font-normal normal-case tracking-normal text-rcommerce-400">(optional)</span>
            </label>
            <input id="profile-phone" type="tel" value={form.phone} onChange={(e) => update('phone', e.target.value)} className="input" autoComplete="tel" />
          </div>
        </div>
        <label className="flex gap-3 items-start mt-5 text-sm cursor-pointer">
          <input type="checkbox" checked={form.accepts_marketing} onChange={(e) => update('accepts_marketing', e.target.checked)} className="mt-1" />
          <span>
            Email me about new products and offers
            <span className="block text-rcommerce-500">You can turn this off at any time.</span>
          </span>
        </label>
        {error && <p className="text-sm text-rcommerce-danger mt-4">{error}</p>}
        <div className="mt-5">
          <button type="submit" disabled={saving} className="btn-primary">{saving ? 'Saving...' : 'Save changes'}</button>
        </div>
        {saved && (
          <p className="mt-4 px-3 py-2.5 border-l-[3px] border-emerald-500 bg-rcommerce-50 text-sm">
            <b>Saved.</b> Your details are updated.
          </p>
        )}
      </form>

      <section className="border border-rcommerce-200 p-6">
        <h3 className="text-lg font-semibold">Password</h3>
        <p className="text-rcommerce-600 mt-1.5 mb-4">We'll email you a link to set a new password.</p>
        <button type="button" onClick={sendPasswordLink} disabled={linkSending} className="btn-secondary">
          {linkSending ? 'Sending...' : 'Send password link'}
        </button>
        {linkError && <p className="text-sm text-rcommerce-danger mt-4">{linkError}</p>}
        {linkSent && (
          <p className="mt-4 px-3 py-2.5 border-l-[3px] border-emerald-500 bg-rcommerce-50 text-sm">
            Check your email: we sent a link to <b>{customer.email}</b>.
          </p>
        )}
      </section>
    </div>
  );
}
