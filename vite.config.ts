import { defineConfig } from 'vite'

// Tauri expects a fixed port and needs the dev server reachable from the webview.
export default defineConfig({
  root: '.',
  clearScreen: false,
  // Only this app's pages: vite otherwise crawls legacy/, whose deps are not
  // installed here, and gives up on pre-bundling altogether.
  optimizeDeps: { entries: ['index.html', 'e2e/*.html'] },
  server: { port: 1420, strictPort: true },
  // TAURI_ENV_, never bare TAURI_: vite's loadEnv copies every matching
  // process.env key into the client bundle, and TAURI_SIGNING_PRIVATE_KEY /
  // TAURI_SIGNING_PRIVATE_KEY_PASSWORD are real Tauri variables. A bare TAURI_
  // prefix would ship the updater signing key inside the app.
  envPrefix: ['VITE_', 'TAURI_ENV_'],
  build: {
    outDir: 'dist',
    emptyOutDir: true,
    // Safari 15 is the floor implied by tauri.conf minimumSystemVersion 12.0.
    target: 'safari15',
    // Tauri v2 sets TAURI_ENV_DEBUG; TAURI_DEBUG was the v1 name.
    sourcemap: !!process.env['TAURI_ENV_DEBUG'],
    minify: process.env['TAURI_ENV_DEBUG'] ? false : 'esbuild',
    rollupOptions: {
      // Split three.js (the bulk of the bundle, and stable) into its own chunk
      // so app code and the vendor rebuild/cache independently. three is ~25 MB
      // of source; its minified chunk is inherently large, so the warning limit
      // covers it — this is a Tauri app served from local disk, where chunk size
      // is not a network cost.
      output: { manualChunks: { three: ['three'] } }
    },
    chunkSizeWarningLimit: 800
  }
})
