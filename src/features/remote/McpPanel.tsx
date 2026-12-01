import "./remote.css";
import { useEffect, useState } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { writeText } from "@tauri-apps/plugin-clipboard-manager";
import { api, type McpStatus } from "../../api";
import { qk, useMcp, useSetSettings, useSettings } from "../../data";
import { t } from "../../i18n";
import { Button } from "../../ui/Button";
import { Switch } from "../../ui/controls";
import { ConfirmDialog } from "../../ui/Dialog";
import { Input } from "../../ui/Field";
import { toast, toastError } from "../../ui/Toast";
import { SettingSection } from "../settings/kit/SettingSection";

/** Claude Desktop's `claude_desktop_config.json` entry: RoALT.exe itself is the stdio bridge. */
function desktopConfig(m: McpStatus) {
  const server = { command: m.exe, args: ["--mcp-stdio"], env: { ROALT_MCP_PORT: String(m.port), ROALT_MCP_TOKEN: m.token } };
  return JSON.stringify({ mcpServers: { roalt: server } }, null, 2);
}

/** Claude Code talks to the HTTP server directly. */
function codeCommand(m: McpStatus) {
  return `claude mcp add --transport http roalt ${m.url} --header "Authorization: Bearer ${m.token}"`;
}

/** The local MCP server: AI apps on this PC (Claude Desktop, Claude Code) control RoALT through it. */
export function McpPanel({ block }: { block?: string }) {
  const qc = useQueryClient();
  const settings = useSettings().data;
  const setSettings = useSetSettings();
  const mcp = useMcp().data;
  const [port, setPort] = useState("");
  const [shown, setShown] = useState(false);
  const [rotating, setRotating] = useState(false);

  useEffect(() => {
    if (settings) setPort(String(settings.mcp.port));
  }, [settings?.mcp.port]);

  if (!settings) return null;
  const m = settings.mcp;
  const refresh = () => void qc.invalidateQueries({ queryKey: qk.mcp });
  const save = (patch: Partial<typeof m>) => setSettings.mutate({ mcp: { ...m, ...patch } }, { onSuccess: refresh });
  const copy = (text: string) => writeText(text).then(() => toast(t("mcp.copied")), toastError);

  const tone = !m.enabled ? "" : mcp?.running ? "is-on" : mcp?.error ? "is-err" : "is-warn";
  const status = !m.enabled ? t("mcp.status.off") : mcp?.running ? t("mcp.status.on", { url: mcp.url }) : mcp?.error ? t("mcp.status.error", { why: mcp.error }) : t("common.loading");
  const ready = m.enabled && !!mcp?.token;

  return (
    <SettingSection sub label="mcp.title" block={block}>
      <div className="remote-card">
        <div className="remote-head">
          <div>
            <div style={{ fontSize: 14, fontWeight: 600, color: "var(--fg)" }}>{t("mcp.title")}</div>
            <div style={{ fontSize: 12.5, color: "var(--fg-2)", marginTop: 2 }}>{t("mcp.text")}</div>
          </div>
          <Switch label={t("mcp.title")} checked={m.enabled} onChange={(enabled) => save({ enabled })} />
        </div>

        <div className="remote-status-row">
          <span className={`remote-dot ${tone}`} />
          <span>{status}</span>
        </div>

        <div className="remote-fields">
          <div className="remote-field">
            <label htmlFor="mcp-port">{t("mcp.port")}</label>
            <Input
              id="mcp-port"
              mono
              inputMode="numeric"
              value={port}
              onChange={(e) => setPort(e.target.value.replace(/\D/g, "").slice(0, 5))}
              onBlur={() => {
                const n = Number(port);
                if (n !== m.port) {
                  if (n >= 1024 && n <= 65535) save({ port: n });
                  else setPort(String(m.port));
                }
              }}
            />
          </div>
          {ready && mcp && (
            <div className="remote-field">
              <label htmlFor="mcp-token">{t("mcp.token")}</label>
              <div style={{ display: "flex", gap: 8 }}>
                <Input id="mcp-token" mono readOnly type={shown ? "text" : "password"} value={mcp.token} />
                <Button size="sm" onClick={() => setShown((v) => !v)}>
                  {shown ? t("mcp.hide") : t("mcp.show")}
                </Button>
                <Button size="sm" onClick={() => void copy(mcp.token)}>
                  {t("common.copy")}
                </Button>
              </div>
            </div>
          )}
        </div>

        {ready && mcp && (
          <>
            <div style={{ fontSize: 12.5, color: "var(--fg-2)" }}>{t("mcp.howTo")}</div>
            <div style={{ display: "flex", flexWrap: "wrap", gap: 8 }}>
              <Button size="sm" variant="primary" onClick={() => void copy(desktopConfig(mcp))}>
                {t("mcp.copyDesktop")}
              </Button>
              <Button size="sm" onClick={() => void copy(codeCommand(mcp))}>
                {t("mcp.copyCode")}
              </Button>
              <Button size="sm" variant="danger" onClick={() => setRotating(true)}>
                {t("mcp.newToken")}
              </Button>
            </div>
          </>
        )}
      </div>

      <ConfirmDialog
        open={rotating}
        onClose={() => setRotating(false)}
        onConfirm={() => {
          setRotating(false);
          api.mcpTokenRotate().then(() => {
            refresh();
            toast(t("mcp.newTokenDone"));
          }, toastError);
        }}
        title={t("mcp.newTokenConfirmTitle")}
        text={t("mcp.newTokenConfirmText")}
        confirmLabel={t("mcp.newToken")}
      />
    </SettingSection>
  );
}
