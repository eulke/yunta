import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig, type Plugin } from "vite";

const devTarget = process.env.YUNTA_DEV_URL ?? "http://127.0.0.1:8787";
const devOrigin = new URL(devTarget).origin;

function devSafariWsCspPlugin(): Plugin {
  return {
    name: "yunta-dev-safari-ws-csp",
    transformIndexHtml(html, ctx) {
      if (!ctx.server) {
        return html;
      }
      const port = ctx.server.config.server.port ?? 5173;
      return html.replace(
        "connect-src 'self';",
        `connect-src 'self' ws://127.0.0.1:${port} ws://localhost:${port};`,
      );
    },
  };
}

export default defineConfig({
  base: "/",
  plugins: [react(), tailwindcss(), devSafariWsCspPlugin()],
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
      "/internal/opened-places": {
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
