import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

const devTarget = process.env.YUNTA_DEV_URL ?? "http://127.0.0.1:8787";
const devOrigin = new URL(devTarget).origin;

export default defineConfig({
  base: "/",
  plugins: [react(), tailwindcss()],
  build: {
    outDir: "../target/web-dist",
    emptyOutDir: true,
    sourcemap: false,
  },
  server: {
    host: "127.0.0.1",
    port: 5173,
    strictPort: true,
    proxy: {
      "/rpc": {
        target: devTarget,
        changeOrigin: true,
        configure(proxy) {
          proxy.on("proxyReq", (proxyReq) => {
            proxyReq.setHeader("origin", devOrigin);
          });
        },
      },
      "/ws": {
        target: devTarget,
        changeOrigin: true,
        ws: true,
        configure(proxy) {
          proxy.on("proxyReq", (proxyReq) => {
            proxyReq.setHeader("origin", devOrigin);
          });
          proxy.on("proxyReqWs", (proxyReq) => {
            proxyReq.setHeader("origin", devOrigin);
          });
        },
      },
    },
  },
});
