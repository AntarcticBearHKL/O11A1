import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';

export default defineConfig({
  plugins: [react()],
  base: './',
  build: {
    outDir: 'dist',
    emptyOutDir: true,
    rollupOptions: {
      input: {
        main: 'index.html',
      },
    },
  },
  server: {
    host: '127.0.0.1',
    port: 5173,
    strictPort: true,
    watch: {
      // Packaging writes `release-*` and `engine-target` under the project
      // root. Watching those multi-hundred-MB trees made Vite crash with
      // EBUSY while a new installer was being built.
      ignored: [
        '**/release/**',
        '**/release-*/**',
        '**/engine-target/**',
        '**/native/target/**',
        '**/dist/**',
      ],
    },
  },
});
