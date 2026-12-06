import { useState } from 'react';
import type { Address } from '../lib/types';
import { apiFetchAuthenticated } from '../lib/api';
import CountryStateFields from './CountryStateFields';

interface Props {
  addresses: Address[];
  onUpdated: () => void;
}

const emptyAddress: Omit<Address, 'id' | 'customer_id'> = {
  first_name: '',
  last_name: '',
  company: null,
  phone: '',
  address1: '',
  address2: null,
  city: '',
  state: null,
  country: 'US',
  zip: '',
  is_default_shipping: false,
  is_default_billing: false,
};

export default function AddressManager({ addresses, onUpdated }: Props) {
  // null: showing the cards; 'new': adding; an Address: editing it.
  const [editing, setEditing] = useState<Address | 'new' | null>(null);
  const [form, setForm] = useState(emptyAddress);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [choosingDefault, setChoosingDefault] = useState<string | null>(null);

  const startNew = () => {
    setEditing('new');
    setForm({ ...emptyAddress, is_default_shipping: addresses.length === 0, is_default_billing: addresses.length === 0 });
    setError(null);
  };

  const startEdit = (addr: Address) => {
    setEditing(addr);
    setForm({ ...addr });
    setError(null);
  };

  const close = () => {
    setEditing(null);
    setForm(emptyAddress);
    setError(null);
  };

  const update = (field: keyof typeof form, value: string | boolean) => {
    setForm((prev) => ({ ...prev, [field]: value }));
  };

  const payloadOf = (a: typeof form) => ({
    ...a,
    company: a.company || null,
    address2: a.address2 || null,
    state: a.state || null,
    phone: (a.phone || '').trim(),
  });

  /// The API keeps whatever flags it is sent, so a new default clears the
  /// flag on the address that held it.
  const clearOtherDefaults = async (keepId: string | null, shipping: boolean, billing: boolean) => {
    for (const other of addresses) {
      if (other.id === keepId) continue;
      const clearShipping = shipping && other.is_default_shipping;
      const clearBilling = billing && other.is_default_billing;
      if (!clearShipping && !clearBilling) continue;
      await apiFetchAuthenticated(`/customers/me/addresses/${other.id}`, {
        method: 'PUT',
        body: JSON.stringify(payloadOf({
          ...other,
          is_default_shipping: clearShipping ? false : other.is_default_shipping,
          is_default_billing: clearBilling ? false : other.is_default_billing,
        })),
      });
    }
  };

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    setLoading(true);
    setError(null);
    try {
      const isEdit = editing !== null && editing !== 'new';
      const saved = await apiFetchAuthenticated<{ id?: string; address?: { id?: string } }>(
        isEdit ? `/customers/me/addresses/${editing.id}` : '/customers/me/addresses',
        { method: isEdit ? 'PUT' : 'POST', body: JSON.stringify(payloadOf(form)) },
      );
      const savedId = isEdit ? editing.id : saved?.address?.id ?? saved?.id ?? null;
      await clearOtherDefaults(savedId, form.is_default_shipping, form.is_default_billing);
      close();
      onUpdated();
    } catch (e: any) {
      setError(e.message || 'Failed to save address');
    } finally {
      setLoading(false);
    }
  };

  const makeDefault = async (addr: Address, shipping: boolean, billing: boolean) => {
    setChoosingDefault(null);
    try {
      await apiFetchAuthenticated(`/customers/me/addresses/${addr.id}`, {
        method: 'PUT',
        body: JSON.stringify(payloadOf({
          ...addr,
          is_default_shipping: addr.is_default_shipping || shipping,
          is_default_billing: addr.is_default_billing || billing,
        })),
      });
      await clearOtherDefaults(addr.id, shipping, billing);
      onUpdated();
    } catch (e: any) {
      alert(e.message || 'Failed to update address');
    }
  };

  const deleteAddress = async (id: string) => {
    if (!confirm('Delete this address?')) return;
    try {
      await apiFetchAuthenticated(`/customers/me/addresses/${id}`, {
        method: 'DELETE',
      });
      onUpdated();
    } catch (e: any) {
      alert(e.message || 'Failed to delete address');
    }
  };

  if (editing !== null) {
    return (
      <form onSubmit={handleSubmit} className="space-y-4">
        <h3 className="text-lg font-semibold">{editing === 'new' ? 'New address' : 'Edit address'}</h3>
        {error && <p className="text-sm text-rcommerce-danger">{error}</p>}
        <div className="grid grid-cols-2 gap-4">
          <input placeholder="First name" value={form.first_name} onChange={(e) => update('first_name', e.target.value)} required className="input" />
          <input placeholder="Last name" value={form.last_name} onChange={(e) => update('last_name', e.target.value)} required className="input" />
        </div>
        <input placeholder="Company (optional)" value={form.company || ''} onChange={(e) => update('company', e.target.value)} className="input" />
        <input placeholder="Address" value={form.address1} onChange={(e) => update('address1', e.target.value)} required className="input" />
        <input placeholder="Apartment, suite, etc. (optional)" value={form.address2 || ''} onChange={(e) => update('address2', e.target.value)} className="input" />
        <div className="grid grid-cols-2 gap-4">
          <input placeholder="City" value={form.city} onChange={(e) => update('city', e.target.value)} required className="input" />
          <input placeholder="Postal code" value={form.zip} onChange={(e) => update('zip', e.target.value)} required className="input" />
        </div>
        <div className="grid grid-cols-2 gap-4">
          <CountryStateFields
            country={form.country}
            onCountryChange={(value) => setForm((prev) => ({ ...prev, country: value, state: null }))}
            state={form.state || ''}
            onStateChange={(value) => update('state', value)}
            className="input"
          />
        </div>
        <input type="tel" placeholder="Phone" value={form.phone || ''} onChange={(e) => update('phone', e.target.value)} required className="input" />
        <div className="flex gap-4">
          <label className="flex items-center gap-2 text-sm">
            <input type="checkbox" checked={form.is_default_shipping} onChange={(e) => update('is_default_shipping', e.target.checked)} />
            Default shipping
          </label>
          <label className="flex items-center gap-2 text-sm">
            <input type="checkbox" checked={form.is_default_billing} onChange={(e) => update('is_default_billing', e.target.checked)} />
            Default billing
          </label>
        </div>
        <div className="flex gap-3">
          <button type="submit" disabled={loading} className="btn-primary">{loading ? 'Saving...' : 'Save address'}</button>
          <button type="button" onClick={close} className="btn-secondary">Cancel</button>
        </div>
      </form>
    );
  }

  const linkClass = 'underline decoration-rcommerce-accent underline-offset-4 hover:text-rcommerce-accent';

  return (
    <div className="space-y-4">
      {addresses.length === 0 && <p className="text-rcommerce-600">No saved addresses yet.</p>}
      <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-3 gap-4">
        {addresses.map((addr) => {
          const isDefaultBoth = addr.is_default_shipping && addr.is_default_billing;
          return (
            <div key={addr.id} className="border border-rcommerce-200 p-5 flex flex-col leading-relaxed">
              {(addr.is_default_shipping || addr.is_default_billing) && (
                <div className="flex flex-wrap gap-1.5 mb-2">
                  {addr.is_default_shipping && <span className="text-xs px-2 py-0.5 bg-rcommerce-100 text-rcommerce-600">Default shipping</span>}
                  {addr.is_default_billing && <span className="text-xs px-2 py-0.5 bg-rcommerce-100 text-rcommerce-600">Default billing</span>}
                </div>
              )}
              <p className="font-semibold">{addr.first_name} {addr.last_name}</p>
              {addr.company && <p className="text-sm text-rcommerce-500">{addr.company}</p>}
              <p className="text-sm text-rcommerce-900">{addr.address1}</p>
              {addr.address2 && <p className="text-sm text-rcommerce-900">{addr.address2}</p>}
              <p className="text-sm text-rcommerce-900">{[addr.city, addr.state].filter(Boolean).join(', ')} {addr.zip}</p>
              <p className="text-sm text-rcommerce-900">{addr.country}</p>
              {addr.phone && <p className="text-sm text-rcommerce-500">{addr.phone}</p>}
              <div className="mt-auto pt-3 flex flex-wrap gap-x-4 gap-y-1 text-sm">
                <button type="button" onClick={() => startEdit(addr)} className={linkClass}>Edit</button>
                <button type="button" onClick={() => deleteAddress(addr.id)} className={linkClass}>Remove</button>
                {!isDefaultBoth && choosingDefault !== addr.id && (
                  <button type="button" onClick={() => setChoosingDefault(addr.id)} className={linkClass}>Make default</button>
                )}
              </div>
              {choosingDefault === addr.id && (
                <div className="mt-3 text-sm">
                  <p className="text-rcommerce-600 mb-1.5">Default for:</p>
                  <div className="flex flex-wrap gap-x-4 gap-y-1">
                    {!addr.is_default_shipping && <button type="button" onClick={() => makeDefault(addr, true, false)} className={linkClass}>Shipping</button>}
                    {!addr.is_default_billing && <button type="button" onClick={() => makeDefault(addr, false, true)} className={linkClass}>Billing</button>}
                    {!addr.is_default_shipping && !addr.is_default_billing && <button type="button" onClick={() => makeDefault(addr, true, true)} className={linkClass}>Both</button>}
                    <button type="button" onClick={() => setChoosingDefault(null)} className="text-rcommerce-500 hover:text-rcommerce-900">Cancel</button>
                  </div>
                </div>
              )}
            </div>
          );
        })}
        <button
          type="button"
          onClick={startNew}
          className="border border-dashed border-rcommerce-300 min-h-[10.5rem] flex items-center justify-center text-sm font-semibold uppercase tracking-widest text-rcommerce-600 hover:border-rcommerce-900 hover:text-rcommerce-900 transition-colors"
        >
          + Add a new address
        </button>
      </div>
    </div>
  );
}
