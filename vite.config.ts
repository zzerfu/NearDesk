import { defineConfig } from "vite";

// Tauri 会以固定端口启动 dev server，这里禁用自动切换端口，避免 devUrl 对不上。
export default defineConfig({
  clearScreen: false,
  server: {
    port: 5173,
    strictPort: true,
  },
  build: {
    target: "es2021",
    outDir: "dist",
    emptyOutDir: true,
    sourcemap: false,
    rollupOptions: {
      input: {
        main: "index.html",
        permissions: "permissions.html",
        "permission-helper": "permission-helper.html",
        settings: "settings.html",
        transfers: "transfers.html",
        screensaver: "screensaver.html",
      },
    },
  },
});
