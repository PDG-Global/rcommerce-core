import { defineConfig } from 'astro/config';

export default defineConfig({
  output: 'static',
  server: { port: 4322 },
  devToolbar: { enabled: false },
});
