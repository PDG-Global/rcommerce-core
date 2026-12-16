/// <reference path="../.astro/types.d.ts" />

interface ImportMetaEnv {
  readonly PUBLIC_API_BASE?: string;
  readonly PUBLIC_ADMIN_STUB?: string;
  readonly PUBLIC_STORE_NAME?: string;
  readonly PUBLIC_STORE_TIMEZONE?: string;
  readonly PUBLIC_STORE_TZ_LABEL?: string;
}
interface ImportMeta {
  readonly env: ImportMetaEnv;
}
