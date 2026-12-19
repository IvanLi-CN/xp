import { defineConfig, type Plugin } from "vite";

// Production is one HTML document inlined into the binary by `scripts/build-client-page.mjs`.
// In dev this server is the page's origin: it serves the sources with HMR and forwards
// `/api/*` to a running daemon, so the page needs no environment switch.
const daemon = process.env.XP_CLIENT_DAEMON ?? "http://127.0.0.1:6170";
// The host's browser preview may already own a port (a forwarded tab), so the page port follows
// the environment instead of forcing a second proxy in front of it.
const port = Number(process.env.XP_CLIENT_PAGE_PORT ?? 6173);

export default defineConfig({
  server: {
    host: "127.0.0.1",
    port,
    strictPort: true,
    proxy: { "/api": { target: daemon } },
  },
  build: { outDir: "dist", emptyOutDir: true, target: "es2022", assetsInlineLimit: 0 },
  plugins: [devToken()],
});

// The daemon keeps its token in a file; the dev server logs in from the environment instead of
// making every reload go through the login form.
function devToken(): Plugin {
  const token = process.env.XP_CLIENT_TOKEN ?? "";
  return {
    name: "xp-client-dev-token",
    apply: "serve",
    transformIndexHtml(html) {
      if (!token) return html;
      const value = JSON.stringify(token);
      const script = `<script>localStorage.setItem("xp-client-token", ${value});</script>`;
      return html.replace("</head>", `${script}</head>`);
    },
  };
}
