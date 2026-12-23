import { useEffect, useMemo, useRef, useState } from "react";
import { ChevronDown, Laptop, RefreshCw, ShieldAlert } from "lucide-react";
import { api } from "../api";
import { tr as t, useI18n } from "../i18n";
import type {
  DialStateInfo,
  InviteBundle,
  MeshInfoPayload,
  MeshRoutingPolicy,
  MeshSettings,
  ParsedInvitePreview,
  RemoteNodeInfo,
  RemoteNodeProfile,
  Room,
} from "../types";

interface MeshPanelProps {
  room: Room | null;
  meshInfo: MeshInfoPayload | null;
  expanded: boolean;
  onExpandedChange: (v: boolean) => void;
  onRefreshMesh: () => void;
  skillDiffSection: React.ReactNode;
}

type ProxyKind = "direct" | "system" | "http" | "socks5";

function splitProxy(raw: string | null | undefined): { kind: ProxyKind; addr: string } {
  const v = (raw ?? "").trim();
  if (!v || v === "direct") return { kind: "direct", addr: "" };
  if (v === "system") return { kind: "system", addr: "" };
  if (v.startsWith("http://") || v.startsWith("https://")) {
    return { kind: "http", addr: v.replace(/^https?:\/\//, "") };
  }
  if (v.startsWith("socks5://") || v.startsWith("socks5h://")) {
    return { kind: "socks5", addr: v.replace(/^socks5h?:\/\//, "") };
  }
  return { kind: "http", addr: v };
}

function joinProxy(kind: ProxyKind, addr: string): string {
  const clean = addr.trim();
  if (kind === "direct") return "direct";
  if (kind === "system") return "system";
  if (!clean) return "direct";
  return kind === "socks5" ? `socks5://${clean}` : `http://${clean}`;
}

function fmtCountdown(msLeft: number): string {
  const sec = Math.max(0, Math.floor(msLeft / 1000));
  return `${Math.floor(sec / 60)}:${String(sec % 60).padStart(2, "0")}`;
}

function quoteShellArg(val: string): string {
  const isWin = typeof navigator !== "undefined" && /win/i.test(navigator.userAgent);
  if (isWin) {
    // PowerShell double-quoted escaping (backtick escapes ` " $ )
    return `"${val.replace(/`/g, "``").replace(/"/g, '`"').replace(/\$/g, "`$")}"`;
  }
  return `"${val
    .replace(/\\/g, "\\\\")
    .replace(/"/g, '\\"')
    .replace(/\$/g, "\\$")
    .replace(/`/g, "\\`")}"`;
}

function nodePathBadge(node: RemoteNodeInfo): { dot: string; border: string; label: string } {
  const rtt = typeof node.rtt_ms === "number" ? ` · ${node.rtt_ms}ms` : "";
  if (node.link_mode === "p2p") {
    return {
      dot: "bg-[#22c55e]",
      border: "border-[#22c55e]/45 bg-[#22c55e]/10",
      label: `P2P${rtt}`,
    };
  }
  if (node.link_mode === "direct_wan") {
    return {
      dot: "bg-[#3b82f6]",
      border: "border-[#3b82f6]/45 bg-[#3b82f6]/10",
      label: `${t("直连", "Direct")}${rtt}`,
    };
  }
  if (node.link_mode === "relay") {
    return {
      dot: "bg-[#f59e0b]",
      border: "border-[#f59e0b]/45 bg-[#f59e0b]/10",
      label: `${t("中继", "Relay")}${rtt}`,
    };
  }
  return {
    dot: "bg-[#22c55e]",
    border: "border-[#22c55e]/45 bg-[#22c55e]/10",
    label: `LAN${rtt}`,
  };
}

function dialPhaseLabel(phase: DialStateInfo["phase"]): string {
  switch (phase) {
    case "probing_lan":
      return t("探测局域网/直连", "Probing LAN/direct");
    case "hole_punching":
      return t("P2P 打洞中", "P2P hole-punching");
    case "relaying":
      return t("中继 E2EE 连接中", "Connecting via relay (E2EE)");
    case "waiting_backoff":
      return t("等待重试", "Waiting to retry");
    case "rejected":
      return t("鉴权拒绝/已吊销", "Auth rejected / revoked");
    case "cancelled":
      return t("已取消", "Cancelled");
    case "connected":
      return t("已连接", "Connected");
    default:
      return phase;
  }
}

function makeSafeNodeId(name: string): string {
  const slug = name
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9_]+/g, "-")
    .replace(/^-+|-+$/g, "");
  const rand = Math.random().toString(36).slice(2, 10);
  return slug ? `${slug}-${rand}` : `peer-${rand}`;
}

export function MeshPanel({
  room,
  meshInfo,
  expanded,
  onExpandedChange,
  onRefreshMesh,
  skillDiffSection,
}: MeshPanelProps) {
  const { tr } = useI18n();
  const [profiles, setProfiles] = useState<RemoteNodeProfile[]>([]);
  const [view, setView] = useState<"nodes" | "pairing">("nodes");
  const [pairTab, setPairTab] = useState<"invite" | "join">("invite");
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [manualOpen, setManualOpen] = useState(false);
  const [expandedNodeId, setExpandedNodeId] = useState<string | null>(null);
  const [hint, setHint] = useState<{ text: string; tone: "ok" | "err" | "warn" } | null>(null);

  const hintTimerRef = useRef<number | null>(null);
  const didAutoPickViewRef = useRef(false);

  // Host invite state
  const [invite, setInvite] = useState<InviteBundle | null>(null);
  const [nowTs, setNowTs] = useState(() => Date.now());
  const [inviteBusy, setInviteBusy] = useState(false);

  // Client invite join state (separate proxy state so manual editor never hijacks it!)
  const [inviteRaw, setInviteRaw] = useState("");
  const [invitePreview, setInvitePreview] = useState<ParsedInvitePreview | null>(null);
  const [joinProxyKind, setJoinProxyKind] = useState<ProxyKind>("direct");
  const [joinProxyAddr, setJoinProxyAddr] = useState("");
  const [joinBusy, setJoinBusy] = useState(false);

  // Manual / headless editor state (isolated from invite join)
  const [editingId, setEditingId] = useState<string | null>(null);
  const [profName, setProfName] = useState("");
  const [profEndpoints, setProfEndpoints] = useState("");
  const [proxyKind, setProxyKind] = useState<ProxyKind>("direct");
  const [proxyAddr, setProxyAddr] = useState("");
  const [profMode, setProfMode] = useState<string>("auto");
  const [connectPairCode, setConnectPairCode] = useState("");
  const [publicWsWarn, setPublicWsWarn] = useState(false);

  // Settings draft
  const [settingsDraft, setSettingsDraft] = useState<MeshSettings>({
    routing_policy: "auto",
    relay_mode: "default",
    custom_relay_url: null,
    relay_auth_key: null,
    has_relay_auth_key: false,
    clear_relay_auth_key: false,
    relay_proxy_url: null,
    iroh_enabled: true,
  });
  const [savingSettings, setSavingSettings] = useState(false);

  const onlineNodes = meshInfo?.nodes ?? [];
  const dialStates = meshInfo?.dial_states ?? [];
  const activeDials = useMemo(
    () =>
      dialStates.filter((d) =>
        ["probing_lan", "hole_punching", "relaying", "waiting_backoff"].includes(d.phase),
      ),
    [dialStates],
  );
  const dialKey = useMemo(
    () => dialStates.map((d) => `${d.node_id}:${d.phase}:${d.updated_at}`).join("|"),
    [dialStates],
  );
  const authorizedOffline = useMemo(() => {
    const onlineSet = new Set(onlineNodes.map((n) => n.node_id));
    return (meshInfo?.authorized_peers ?? []).filter(
      (a) => !a.revoked_at && !onlineSet.has(a.peer_node_id),
    );
  }, [meshInfo?.authorized_peers, onlineNodes]);

  const showFull = expanded || onlineNodes.length > 0 || activeDials.length > 0;
  const irohAvailable = Boolean(meshInfo?.iroh_available);

  function flash(text: string, tone: "ok" | "err" | "warn" = "ok") {
    if (hintTimerRef.current !== null) {
      window.clearTimeout(hintTimerRef.current);
    }
    setHint({ text, tone });
    hintTimerRef.current = window.setTimeout(() => {
      hintTimerRef.current = null;
      setHint(null);
    }, 3200);
  }

  useEffect(() => {
    return () => {
      if (hintTimerRef.current !== null) {
        window.clearTimeout(hintTimerRef.current);
      }
    };
  }, []);

  function resetManualForm() {
    setEditingId(null);
    setProfName("");
    setProfEndpoints("");
    setProxyKind("direct");
    setProxyAddr("");
    setProfMode("auto");
    setConnectPairCode("");
    setPublicWsWarn(false);
  }

  const [profilesLoaded, setProfilesLoaded] = useState(false);

  async function reloadProfiles() {
    try {
      setProfiles(await api.listRemoteNodeProfiles());
    } catch {
      // ignore transient error
    } finally {
      setProfilesLoaded(true);
    }
  }

  useEffect(() => {
    if (!showFull) return;
    reloadProfiles();
  }, [showFull, onlineNodes.length, dialKey]);

  // Only sync settings draft when the settings drawer is CLOSED (never overwrite in-progress edits!)
  useEffect(() => {
    if (!settingsOpen && meshInfo?.settings) {
      setSettingsDraft({
        ...meshInfo.settings,
        relay_auth_key: null,
        clear_relay_auth_key: false,
      });
    }
  }, [settingsOpen, meshInfo?.settings]);

  // Auto-select "pairing" ONLY once on initial expand after profiles load (never kick user out!)
  useEffect(() => {
    if (!showFull || !profilesLoaded || didAutoPickViewRef.current) return;
    didAutoPickViewRef.current = true;
    if (
      onlineNodes.length === 0 &&
      profiles.length === 0 &&
      activeDials.length === 0 &&
      authorizedOffline.length === 0
    ) {
      setView("pairing");
    }
  }, [
    showFull,
    profilesLoaded,
    onlineNodes.length,
    profiles.length,
    activeDials.length,
    authorizedOffline.length,
  ]);

  useEffect(() => {
    setHint(null);
  }, [room?.id]);

  // Self-stopping countdown timer while invite is active
  useEffect(() => {
    if (!invite || invite.expires_at <= Date.now()) return;
    const t = window.setInterval(() => {
      const now = Date.now();
      setNowTs(now);
      if (now >= invite.expires_at) {
        window.clearInterval(t);
      }
    }, 1000);
    return () => window.clearInterval(t);
  }, [invite]);

  // Debounced local invite preview
  useEffect(() => {
    const trimmed = inviteRaw.trim();
    if (!trimmed) {
      setInvitePreview(null);
      return;
    }
    let cancelled = false;
    const timer = window.setTimeout(() => {
      api
        .parseInviteCode(trimmed)
        .then((p) => !cancelled && setInvitePreview(p))
        .catch(() => !cancelled && setInvitePreview(null));
    }, 180);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [inviteRaw]);

  // Debounced plaintext public ws:// warning
  useEffect(() => {
    const eps = profEndpoints
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean);
    if (eps.length === 0) {
      setPublicWsWarn(false);
      return;
    }
    let cancelled = false;
    const timer = window.setTimeout(() => {
      Promise.all(eps.map((u) => api.checkInsecureWs(u).catch(() => false))).then((res) => {
        if (!cancelled) setPublicWsWarn(res.some(Boolean));
      });
    }, 200);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [profEndpoints]);

  async function handleGenerateInvite() {
    setInviteBusy(true);
    try {
      const b = await api.createInviteBundle();
      setInvite(b);
      setNowTs(Date.now());
      onRefreshMesh();
    } catch (e) {
      flash(tr(`生成口令失败：${String(e)}`, `Failed to generate code: ${String(e)}`), "err");
    } finally {
      setInviteBusy(false);
    }
  }

  async function handleRevokeInvite() {
    try {
      await api.revokeInviteCode();
      setInvite(null);
      flash(tr("已作废当前邀请口令", "Current invite code revoked"), "ok");
      onRefreshMesh();
    } catch (e) {
      flash(tr(`作废失败：${String(e)}`, `Revoke failed: ${String(e)}`), "err");
    }
  }

  async function handleCopyInvite() {
    if (!invite) return;
    try {
      await navigator.clipboard.writeText(invite.invite_code);
      flash(tr("已复制邀请口令，发给另一台电脑粘贴即可", "Invite code copied — paste it on the other computer"), "ok");
    } catch (e) {
      flash(tr(`复制失败：${String(e)}`, `Copy failed: ${String(e)}`), "err");
    }
  }

  async function handleConnectInvite() {
    if (!invitePreview?.valid) return;
    setJoinBusy(true);
    try {
      const proxy = joinProxy(joinProxyKind, joinProxyAddr);
      await api.connectWithInvite(inviteRaw.trim(), proxy);
      await reloadProfiles();
      setInviteRaw("");
      setView("nodes");
      flash(tr(`已发起自动选路连接 ${invitePreview.node_name}`, `Started auto-routed connection to ${invitePreview.node_name}`), "ok");
      onRefreshMesh();
    } catch (e) {
      flash(tr(`连接失败：${String(e)}`, `Connection failed: ${String(e)}`), "err");
    } finally {
      setJoinBusy(false);
    }
  }

  function startEditProfile(p: RemoteNodeProfile) {
    setEditingId(p.node_id);
    setProfName(p.node_name);
    setProfEndpoints(p.endpoints.join(", "));
    const sp = splitProxy(p.proxy_url);
    setProxyKind(sp.kind);
    setProxyAddr(sp.addr);
    setProfMode(p.transport_mode || "auto");
    setConnectPairCode("");
    setView("pairing");
    setPairTab("join");
    setManualOpen(true);
  }

  async function handleSaveManual(connectNow: boolean) {
    if (!profName.trim()) {
      flash(tr("请填写节点名", "Please enter a node name"), "warn");
      return;
    }
    const id = editingId ?? makeSafeNodeId(profName);
    const existing = profiles.find((p) => p.node_id === id);
    const eps = profEndpoints
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean);
    const profile: RemoteNodeProfile = {
      node_id: id,
      node_name: profName.trim(),
      endpoints: eps,
      proxy_url: joinProxy(proxyKind, proxyAddr),
      transport_mode: profMode,
      enabled: existing?.enabled ?? true,
      updated_at: Date.now(),
      relay_url: existing?.relay_url ?? null,
      relay_channel: existing?.relay_channel ?? null,
      iroh_endpoint_id: existing?.iroh_endpoint_id ?? null,
      iroh_relay_url: existing?.iroh_relay_url ?? null,
      iroh_addrs: existing?.iroh_addrs ?? [],
      auto_connect: existing?.auto_connect ?? true,
    };
    try {
      await api.upsertRemoteNodeProfile(profile);
      await reloadProfiles();
    } catch (e) {
      flash(tr(`保存配置失败：${String(e)}`, `Failed to save config: ${String(e)}`), "err");
      return;
    }

    const codeToUse = connectPairCode.trim() || null;
    if (connectNow) {
      try {
        await api.connectPeer(profile.node_id, codeToUse, null);
        resetManualForm();
        setManualOpen(false);
        setView("nodes");
        flash(tr(`已保存并发起连接 ${profile.node_name}`, `Saved and connecting to ${profile.node_name}`), "ok");
        onRefreshMesh();
      } catch (e) {
        flash(tr(`已保存配置，但发起连接失败：${String(e)}`, `Config saved, but connection failed: ${String(e)}`), "warn");
      }
    } else {
      resetManualForm();
      setManualOpen(false);
      flash(tr(`已保存节点 ${profile.node_name}`, `Saved node ${profile.node_name}`), "ok");
      onRefreshMesh();
    }
  }

  async function handleCopyHeadlessCmd(p: RemoteNodeProfile) {
    try {
      const eps = p.endpoints.length > 0 ? quoteShellArg(p.endpoints.join(",")) : "";
      const px = p.proxy_url ? ` --proxy ${quoteShellArg(p.proxy_url)}` : "";
      let cmd = "";
      if (eps) {
        const codeInfo = await api.createPairingCode();
        cmd = `agora-node --endpoints ${eps}${px} --pair-code ${codeInfo.code} --name ${quoteShellArg(p.node_name)}`;
      } else {
        const b = await api.createInviteBundle();
        if (b.lan_addrs.length === 0) {
          flash(tr("当前无可用局域网直连地址，无头节点请先填写 --endpoints", "No LAN direct address available — fill --endpoints for headless nodes first"), "warn");
          return;
        }
        setInvite(b);
        setNowTs(Date.now());
        cmd = `agora-node --invite ${quoteShellArg(b.invite_code)}${px} --name ${quoteShellArg(p.node_name)}`;
      }
      await navigator.clipboard.writeText(cmd);
      onRefreshMesh();
      flash(tr(`已复制 ${p.node_name} 启动命令（含新配对码）`, `Copied ${p.node_name} launch command (with new pair code)`), "ok");
    } catch (e) {
      flash(tr(`复制失败：${String(e)}`, `Copy failed: ${String(e)}`), "err");
    }
  }

  async function handleSaveSettings() {
    setSavingSettings(true);
    try {
      const saved = await api.updateMeshSettings(settingsDraft);
      setSettingsDraft({
        ...saved,
        relay_auth_key: null,
        clear_relay_auth_key: false,
      });
      setSettingsOpen(false);
      flash(tr("已保存跨机网络与中继设置", "Mesh network & relay settings saved"), "ok");
      onRefreshMesh();
    } catch (e) {
      flash(tr(`保存设置失败：${String(e)}`, `Failed to save settings: ${String(e)}`), "err");
    } finally {
      setSavingSettings(false);
    }
  }

  if (!showFull) {
    return (
      <button
        type="button"
        onClick={() => onExpandedChange(true)}
        className="w-full px-3 py-2 rounded-xl border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)]/50 flex items-center justify-between gap-2 text-xs text-[var(--muted)]"
      >
        <span className="inline-flex items-center gap-1.5 min-w-0">
          <Laptop className="w-3.5 h-3.5 text-[var(--primary)] shrink-0" />
          <span className="text-[var(--fg)] font-medium shrink-0">{tr("跨机协作", "Mesh P2P")}</span>
          <span className="truncate">
            · {tr("单机", "Local")} ({meshInfo?.self_node.node_name ?? tr("本机", "This PC")})
          </span>
        </span>
        <span className="inline-flex items-center gap-0.5 text-[var(--fg)] shrink-0 font-medium">
          {tr("配对 / 连接", "Pair / Connect")} <ChevronDown className="w-3 h-3" />
        </span>
      </button>
    );
  }

  const inviteMsLeft = invite ? Math.max(0, invite.expires_at - nowTs) : 0;
  const inviteActive = Boolean(invite && inviteMsLeft > 0);
  const liveAttemptsLeft = meshInfo?.pairing_attempts_left ?? invite?.attempts_left ?? 5;
  const routingLabel: Record<string, string> = {
    auto: tr("自动双轨", "Auto Dual-Track"),
    relay_only: tr("仅自建中继", "Custom Relay Only"),
    iroh_only: tr("仅 iroh", "iroh P2P Only"),
    lan_only: tr("仅局域网", "LAN Only"),
  };
  const savedSettings = meshInfo?.settings;
  const savedRoutingPolicy = savedSettings?.routing_policy ?? "auto";
  const willBundleRelay =
    ["auto", "relay_only"].includes(savedRoutingPolicy) &&
    savedSettings?.relay_mode === "custom" &&
    Boolean(savedSettings?.custom_relay_url?.trim());
  const willBundleIroh =
    ["auto", "iroh_only"].includes(savedRoutingPolicy) &&
    irohAvailable &&
    (savedSettings?.iroh_enabled ?? true);

  return (
    <div className="p-3 rounded-xl border border-[var(--border)] bg-[var(--card)] space-y-2.5 text-xs">
      {/* Header */}
      <div className="flex items-center justify-between gap-2">
        <span className="font-semibold inline-flex items-center gap-1.5 text-[var(--fg)] min-w-0">
          <Laptop className="w-3.5 h-3.5 text-[var(--primary)] shrink-0" />
          <span className="truncate">{tr("跨机协作", "Mesh P2P")}</span>
          <span className="font-normal text-[var(--muted)] shrink-0">
            {onlineNodes.length > 0
              ? tr(`${onlineNodes.length} 在线`, `${onlineNodes.length} online`)
              : tr("未连接", "Offline")}
          </span>
        </span>
        <div className="flex items-center gap-2 shrink-0">
          <button
            type="button"
            onClick={() => {
              const next = view === "pairing" ? "nodes" : "pairing";
              if (next === "nodes") resetManualForm();
              setView(next);
            }}
            className="font-medium text-[var(--fg)] hover:text-[var(--primary)]"
          >
            {view === "pairing" ? tr("看节点", "Nodes") : tr("+ 配对", "+ Pair")}
          </button>
          <button
            type="button"
            onClick={() => {
              if (!settingsOpen && meshInfo?.settings) {
                setSettingsDraft({
                  ...meshInfo.settings,
                  relay_auth_key: null,
                  clear_relay_auth_key: false,
                });
              }
              setSettingsOpen((v) => !v);
            }}
            className="text-[var(--muted)] hover:text-[var(--fg)]"
          >
            {tr("设置", "Settings")}
          </button>
          {onlineNodes.length === 0 && activeDials.length === 0 && (
            <button
              type="button"
              onClick={() => onExpandedChange(false)}
              className="text-[var(--muted)] hover:text-[var(--fg)]"
            >
              {tr("收起", "Hide")}
            </button>
          )}
        </div>
      </div>

      {/* Room-level local_only compliance banner (global node list stays clear) */}
      {room?.local_only && (
        <div className="px-2.5 py-1.5 rounded-lg border border-[#f59e0b]/45 bg-[#f59e0b]/10 text-[var(--fg)] leading-snug flex items-start gap-1.5">
          <ShieldAlert className="w-3.5 h-3.5 text-[#f59e0b] shrink-0 mt-0.5" />
          <span>
            {tr(
              "仅限本机：已拦截本房间跨机派活、Skill 同步与 MCP 转发",
              "Local-Only: remote dispatch, Skill sync & MCP forwarding blocked in this room",
            )}
          </span>
        </div>
      )}

      {/* Pairing / Connection View */}
      {view === "pairing" && (
        <div className="space-y-2">
          <div className="grid grid-cols-2 gap-1 p-0.5 rounded-lg border border-[var(--border)] bg-[var(--bg)]">
            <button
              type="button"
              onClick={() => {
                setPairTab("invite");
                resetManualForm();
              }}
              className={`py-1.5 rounded-md font-medium transition ${
                pairTab === "invite"
                  ? "bg-[var(--primary)] text-white shadow-sm"
                  : "text-[var(--muted)] hover:text-[var(--fg)]"
              }`}
            >
              {tr("邀请别人连我", "Invite Peer")}
            </button>
            <button
              type="button"
              onClick={() => setPairTab("join")}
              className={`py-1.5 rounded-md font-medium transition ${
                pairTab === "join"
                  ? "bg-[var(--primary)] text-white shadow-sm"
                  : "text-[var(--muted)] hover:text-[var(--fg)]"
              }`}
            >
              {tr("我连别人", "Join Peer")}
            </button>
          </div>

          {pairTab === "invite" ? (
            <div className="p-2.5 rounded-lg border border-[var(--border)] bg-[var(--bg)] space-y-2">
              {!inviteActive ? (
                <>
                  <div className="text-[var(--muted)] leading-snug">
                    {tr("生成一次性短口令（按「", "Generate a one-time passcode (packaging LAN addresses per ")}{routingLabel[savedRoutingPolicy] ?? tr("自动双轨", "Auto Dual-Track")}{tr("」打包局域网地址", "")}
                    {willBundleRelay ? tr(" + 自建中继", " + self-hosted relay") : ""}
                    {willBundleIroh ? " + iroh" : ""}
                    {tr("）。", ").")}
                  </div>
                  <button
                    type="button"
                    disabled={inviteBusy}
                    onClick={handleGenerateInvite}
                    className="w-full py-1.5 rounded-md bg-[var(--primary)] text-white font-medium disabled:opacity-50"
                  >
                    {inviteBusy ? tr("生成中…", "Generating…") : tr("生成邀请口令", "Generate invite code")}
                  </button>
                </>
              ) : (
                <>
                  <div className="flex items-center justify-between gap-2">
                    <span className="text-[var(--muted)]">
                      {tr("配对码", "Pair code")} <strong className="font-mono text-[var(--fg)]">{invite?.pair_code}</strong>
                    </span>
                    <span className="font-mono text-[var(--fg)]">
                      {fmtCountdown(inviteMsLeft)}
                    </span>
                  </div>
                  <div className="w-full h-1 rounded-full bg-[var(--border)] overflow-hidden">
                    <div
                      className="h-full bg-[var(--primary)] transition-all"
                      style={{ width: `${Math.min(100, Math.round((inviteMsLeft / 300_000) * 100))}%` }}
                    />
                  </div>
                  <div className="p-2 rounded border border-[var(--border)] bg-[var(--card)] font-mono break-all line-clamp-2 select-all text-[var(--fg)]">
                    {invite?.invite_code}
                  </div>
                  <div className="text-[var(--muted)] font-mono truncate">
                    {invite?.lan_addrs[0] ?? tr("无局域网 IP", "No LAN IP")}
                    {invite?.relay_url ? tr(" · 中继已就绪", " · relay ready") : ""}
                    {tr(` · 可错 ${liveAttemptsLeft}/5`, ` · ${liveAttemptsLeft}/5 attempts left`)}
                  </div>
                  <div className="flex gap-1.5">
                    <button
                      type="button"
                      onClick={handleCopyInvite}
                      className="flex-1 py-1.5 rounded-md bg-[var(--primary)] text-white font-medium"
                    >
                      {tr("复制口令", "Copy code")}
                    </button>
                    <button
                      type="button"
                      disabled={inviteBusy}
                      onClick={handleGenerateInvite}
                      className="px-2.5 py-1.5 rounded-md border border-[var(--border)] bg-[var(--card)] text-[var(--fg)]"
                    >
                      {tr("刷新", "Refresh")}
                    </button>
                    <button
                      type="button"
                      onClick={handleRevokeInvite}
                      className="px-2.5 py-1.5 rounded-md border border-[var(--border)] bg-[var(--card)] text-[#ef4444]"
                    >
                      {tr("作废", "Revoke")}
                    </button>
                  </div>
                </>
              )}
            </div>
          ) : (
            <div className="p-2.5 rounded-lg border border-[var(--border)] bg-[var(--bg)] space-y-2">
              <textarea
                rows={2}
                value={inviteRaw}
                onChange={(e) => setInviteRaw(e.target.value)}
                placeholder={tr("粘贴对方发来的 agora://v1/... 口令", "Paste the agora://v1/... code from the other side")}
                className="w-full p-2 rounded-md border border-[var(--border)] bg-[var(--card)] text-[var(--fg)] font-mono text-xs resize-none focus:outline-none focus:border-[var(--primary)]"
              />
              <div className="flex gap-1.5">
                <select
                  value={joinProxyKind}
                  onChange={(e) => setJoinProxyKind(e.target.value as ProxyKind)}
                  className="w-24 px-1.5 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-[var(--fg)] shrink-0"
                >
                  <option value="direct">{tr("直连", "Direct")}</option>
                  <option value="system">{tr("系统代理", "System proxy")}</option>
                  <option value="http">HTTP</option>
                  <option value="socks5">SOCKS5</option>
                </select>
                <input
                  value={joinProxyAddr}
                  disabled={joinProxyKind === "direct" || joinProxyKind === "system"}
                  onChange={(e) => setJoinProxyAddr(e.target.value)}
                  placeholder={
                    joinProxyKind === "direct" || joinProxyKind === "system"
                      ? tr("无需代理地址", "No proxy address needed")
                      : "127.0.0.1:7890"
                  }
                  className="flex-1 min-w-0 px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-[var(--fg)] font-mono disabled:opacity-45 focus:outline-none focus:border-[var(--primary)]"
                />
              </div>
              {invitePreview && (
                <div
                  className={`px-2 py-1.5 rounded border leading-snug ${
                    invitePreview.valid
                      ? "border-[#22c55e]/45 bg-[#22c55e]/10 text-[var(--fg)]"
                      : "border-[#ef4444]/45 bg-[#ef4444]/10 text-[var(--fg)]"
                  }`}
                >
                  {invitePreview.valid ? (
                    <>
                      {tr("已解析", "Resolved")} <strong className="font-mono">{invitePreview.node_name}</strong> ·{" "}
                      {[
                        invitePreview.lan_addrs.length > 0 ? "LAN" : null,
                        invitePreview.relay_url ? tr("自建中继", "self-hosted relay") : null,
                        invitePreview.iroh_endpoint_id ? "iroh" : null,
                      ]
                        .filter(Boolean)
                        .join(" + ")}
                    </>
                  ) : (
                    invitePreview.error || tr("口令格式无效", "Invalid code format")
                  )}
                </div>
              )}
              <button
                type="button"
                disabled={!invitePreview?.valid || joinBusy}
                onClick={handleConnectInvite}
                className="w-full py-1.5 rounded-md bg-[var(--primary)] text-white font-medium disabled:opacity-45 disabled:cursor-not-allowed"
              >
                {joinBusy ? tr("发起连接中…", "Connecting…") : tr("自动选路连接", "Auto-route connect")}
              </button>

              {/* Collapsible advanced manual / headless editor */}
              <div className="pt-1.5 border-t border-[var(--border)] space-y-1.5">
                <button
                  type="button"
                  onClick={() => {
                    if (manualOpen) resetManualForm();
                    setManualOpen((v) => !v);
                  }}
                  className="text-[var(--muted)] hover:text-[var(--fg)]"
                >
                  {manualOpen ? tr("收起：手动地址 / 无头服务器", "Collapse: manual addresses / headless server") : tr("高级：手动地址 / 无头服务器", "Advanced: manual addresses / headless server")}{" "}{manualOpen ? "▴" : "▾"}
                </button>
                {manualOpen && (
                  <div className="space-y-1.5 pt-1">
                    <input
                      value={profName}
                      onChange={(e) => setProfName(e.target.value)}
                      placeholder={tr("节点名（如 company-linux）", "Node name (e.g. company-linux)")}
                      className="w-full px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-[var(--fg)] focus:outline-none focus:border-[var(--primary)]"
                    />
                    <input
                      value={profEndpoints}
                      onChange={(e) => setProfEndpoints(e.target.value)}
                      placeholder={tr("多链路地址（逗号分隔 ws:// / wss://）", "Multi-link addresses (comma-separated ws:// / wss://)")}
                      className="w-full px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-[var(--fg)] font-mono focus:outline-none focus:border-[var(--primary)]"
                    />
                    {publicWsWarn && (
                      <div className="px-2 py-1 rounded border border-[#f59e0b]/45 bg-[#f59e0b]/10 text-[var(--fg)]">
                        {tr("检测到非局域网明文 ws://，建议改用邀请口令（E2EE）或 wss://", "Detected non-LAN plaintext ws:// — use an invite code (E2EE) or wss:// instead")}
                      </div>
                    )}
                    <div className="flex gap-1.5">
                      <select
                        value={proxyKind}
                        onChange={(e) => setProxyKind(e.target.value as ProxyKind)}
                        className="w-24 px-1.5 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-[var(--fg)] shrink-0"
                      >
                        <option value="direct">{tr("直连", "Direct")}</option>
                        <option value="system">{tr("系统代理", "System proxy")}</option>
                        <option value="http">HTTP</option>
                        <option value="socks5">SOCKS5</option>
                      </select>
                      <input
                        value={proxyAddr}
                        disabled={proxyKind === "direct" || proxyKind === "system"}
                        onChange={(e) => setProxyAddr(e.target.value)}
                        placeholder={
                          proxyKind === "direct" || proxyKind === "system"
                            ? tr("无需地址", "No address needed")
                            : "127.0.0.1:7890"
                        }
                        className="flex-1 min-w-0 px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-[var(--fg)] font-mono disabled:opacity-45 focus:outline-none focus:border-[var(--primary)]"
                      />
                    </div>
                    <div className="flex gap-1.5">
                      <select
                        value={profMode}
                        onChange={(e) => setProfMode(e.target.value)}
                        className="flex-1 min-w-0 px-1.5 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-[var(--fg)]"
                      >
                        <option value="auto">{tr("模式：跟随全局", "Mode: follow global")}</option>
                        <option value="relay_only">{tr("仅自建中继", "Self-hosted relay only")}</option>
                        <option value="iroh_only" disabled={!irohAvailable}>
                          {tr("仅 iroh", "iroh only")}{!irohAvailable ? tr("（未启用）", " (disabled)") : ""}
                        </option>
                        <option value="lan_only">{tr("仅局域网", "LAN Only")}</option>
                      </select>
                      <input
                        value={connectPairCode}
                        onChange={(e) => setConnectPairCode(e.target.value)}
                        placeholder={tr("6 位码（可选）", "6-digit code (optional)")}
                        className="w-24 shrink-0 px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-[var(--fg)] font-mono focus:outline-none focus:border-[var(--primary)]"
                      />
                    </div>
                    <div className="flex gap-1.5">
                      <button
                        type="button"
                        onClick={() => handleSaveManual(true)}
                        className="flex-1 py-1 rounded bg-[var(--primary)] text-white font-medium"
                      >
                        {editingId ? tr("更新并连接", "Update & connect") : tr("保存并连接", "Save & connect")}
                      </button>
                      <button
                        type="button"
                        onClick={() => handleSaveManual(false)}
                        className="px-2.5 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-[var(--fg)]"
                      >
                        {tr("仅保存", "Save only")}
                      </button>
                    </div>
                  </div>
                )}
              </div>
            </div>
          )}
        </div>
      )}

      {/* Nodes & Live Dial Progress View */}
      {view === "nodes" && (
        <div className="space-y-1.5">
          {activeDials.map((d) => (
            <div
              key={`dial-${d.node_id}`}
              className="p-2 rounded-lg border border-[var(--primary)]/45 bg-[var(--primary)]/10 space-y-1"
            >
              <div className="flex items-center justify-between gap-2">
                <span className="font-medium text-[var(--fg)] truncate">
                  {d.node_name} · {dialPhaseLabel(d.phase)}
                </span>
                <button
                  type="button"
                  onClick={async () => {
                    try {
                      await api.cancelPeerDial(d.node_id);
                      onRefreshMesh();
                    } catch (e) {
                      flash(tr(`取消失败：${String(e)}`, `Cancel failed: ${String(e)}`), "err");
                    }
                  }}
                  className="text-[#ef4444] hover:underline shrink-0"
                >
                  {tr("取消", "Cancel")}
                </button>
              </div>
              <div className="text-[var(--muted)] truncate font-mono">
                {tr(`第 ${d.attempt} 次 · ${d.detail}`, `Attempt ${d.attempt} · ${d.detail}`)}
              </div>
            </div>
          ))}

          {onlineNodes.map((n) => {
            const open = expandedNodeId === n.node_id;
            const badge = nodePathBadge(n);
            const prof = profiles.find((p) => p.node_id === n.node_id);
            return (
              <div
                key={n.node_id}
                className={`rounded-lg border bg-[var(--bg)] overflow-hidden ${
                  open ? "border-[var(--primary)]" : "border-[var(--border)]"
                }`}
              >
                <button
                  type="button"
                  onClick={() => setExpandedNodeId(open ? null : n.node_id)}
                  className="w-full p-2.5 text-left space-y-1"
                >
                  <div className="flex items-center justify-between gap-2">
                    <span className="font-medium text-[var(--fg)] truncate">
                      {n.node_name}{" "}
                      <span className="font-normal text-[var(--muted)]">{n.os}</span>
                    </span>
                    <span
                      className={`inline-flex items-center gap-1 px-1.5 py-0.5 rounded border shrink-0 font-mono text-[var(--fg)] ${badge.border}`}
                    >
                      <span className={`w-1.5 h-1.5 rounded-full ${badge.dot}`} />
                      {badge.label}
                    </span>
                  </div>
                  <div className="flex items-center justify-between gap-2 text-[var(--muted)]">
                    <span className="truncate">
                      {n.harnesses.join(", ") || tr("无 Harness", "No harness")}
                      {(n.toolchains ?? []).length > 0 ? ` · ${n.toolchains.join(" ")}` : ""}
                    </span>
                    <span className="shrink-0">{open ? tr("收起 ▴", "Collapse ▴") : tr("详情 ▾", "Details ▾")}</span>
                  </div>
                </button>
                {open && (
                  <div className="px-2.5 pb-2.5 pt-2 border-t border-[var(--border)] space-y-1.5 text-[var(--muted)]">
                    <div className="flex justify-between gap-2">
                      <span className="shrink-0">{tr("通道", "Channel")}</span>
                      <span className="font-mono text-[var(--fg)] truncate">
                        {n.active_endpoint || tr("直连", "Direct")}
                      </span>
                    </div>
                    <div className="flex justify-between gap-2">
                      <span className="shrink-0">{tr("代理 / 中继", "Proxy / Relay")}</span>
                      <span className="text-[var(--fg)] truncate">
                        {n.proxy_mode || "direct"}
                        {n.relay_url ? ` · ${n.relay_url}` : ""}
                      </span>
                    </div>
                    {n.iroh_endpoint_id && (
                      <div className="flex justify-between gap-2">
                        <span className="shrink-0">iroh ID</span>
                        <span className="font-mono text-[var(--fg)] truncate">
                          {n.iroh_endpoint_id.slice(0, 12)}…
                        </span>
                      </div>
                    )}
                    <div className="flex gap-1.5 pt-1">
                      {prof && (
                        <button
                          type="button"
                          onClick={() => startEditProfile(prof)}
                          className="px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-[var(--fg)]"
                        >
                          {tr("编辑", "Edit")}
                        </button>
                      )}
                      <button
                        type="button"
                        onClick={async () => {
                          try {
                            await api.disconnectPeer(n.node_id);
                            flash(tr(`已断开 ${n.node_name}（保留授权，可免码重连）`, `Disconnected ${n.node_name} (auth kept, reconnect without code)`), "ok");
                            onRefreshMesh();
                          } catch (e) {
                            flash(tr(`断开失败：${String(e)}`, `Disconnect failed: ${String(e)}`), "err");
                          }
                        }}
                        className="flex-1 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-[var(--fg)]"
                      >
                        {tr("断开", "Disconnect")}
                      </button>
                      <button
                        type="button"
                        onClick={async () => {
                          try {
                            await api.revokePeerToken(n.node_id);
                            flash(tr(`已吊销 ${n.node_name} 授权`, `Revoked ${n.node_name} authorization`), "warn");
                            onRefreshMesh();
                          } catch (e) {
                            flash(tr(`吊销失败：${String(e)}`, `Revoke failed: ${String(e)}`), "err");
                          }
                        }}
                        className="px-2.5 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-[#ef4444]"
                      >
                        {tr("吊销", "Revoke")}
                      </button>
                    </div>
                  </div>
                )}
              </div>
            );
          })}

          {profiles
            .filter((p) => !onlineNodes.some((n) => n.node_id === p.node_id))
            .map((p) => (
              <div
                key={p.node_id}
                className="p-2 rounded-lg border border-[var(--border)] bg-[var(--bg)] space-y-1.5"
              >
                <div className="flex items-center justify-between gap-2">
                  <span className="font-medium text-[var(--fg)] truncate">{p.node_name}</span>
                  <span className="text-[var(--muted)] font-mono shrink-0">
                    {tr("离线", "Offline")} · {routingLabel[p.transport_mode] ?? p.transport_mode}
                  </span>
                </div>
                {p.last_error && (
                  <div className="text-[#ef4444] truncate">{p.last_error}</div>
                )}
                <div className="flex gap-1.5">
                  <button
                    type="button"
                    onClick={async () => {
                      try {
                        await api.reconnectPeer(p.node_id);
                        flash(tr(`正在重连 ${p.node_name}`, `Reconnecting ${p.node_name}`), "ok");
                        onRefreshMesh();
                      } catch (e) {
                        flash(String(e), "err");
                      }
                    }}
                    className="flex-1 py-1 rounded bg-[var(--primary)] text-white font-medium"
                  >
                    {tr("重连", "Reconnect")}
                  </button>
                  <button
                    type="button"
                    onClick={() => startEditProfile(p)}
                    className="px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-[var(--fg)]"
                  >
                    {tr("编辑", "Edit")}
                  </button>
                  <button
                    type="button"
                    onClick={() => handleCopyHeadlessCmd(p)}
                    className="px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-[var(--fg)]"
                  >
                    {tr("命令", "Command")}
                  </button>
                  <button
                    type="button"
                    onClick={async () => {
                      try {
                        await api.deleteRemoteNodeProfile(p.node_id);
                        await reloadProfiles();
                        flash(tr(`已删除节点 ${p.node_name}`, `Deleted node ${p.node_name}`), "ok");
                      } catch (e) {
                        flash(tr(`删除失败：${String(e)}`, `Delete failed: ${String(e)}`), "err");
                      }
                    }}
                    className="px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-[#ef4444]"
                  >
                    {tr("删", "Delete")}
                  </button>
                </div>
              </div>
            ))}

          {authorizedOffline.length > 0 && (
            <div className="pt-1.5 border-t border-[var(--border)] space-y-1">
              <div className="text-[var(--muted)]">{tr("已授权设备（离线）", "Authorized devices (offline)")}</div>
              {authorizedOffline.map((a) => (
                <div
                  key={a.token_id}
                  className="px-2 py-1.5 rounded border border-[var(--border)] bg-[var(--bg)] flex items-center justify-between gap-2"
                >
                  <span className="truncate text-[var(--fg)]">{a.peer_name}</span>
                  <button
                    type="button"
                    onClick={async () => {
                      try {
                        await api.revokePeerToken(a.peer_node_id);
                        flash(tr(`已吊销 ${a.peer_name} 的长期授权`, `Revoked ${a.peer_name}'s long-term authorization`), "warn");
                        onRefreshMesh();
                      } catch (e) {
                        flash(tr(`吊销失败：${String(e)}`, `Revoke failed: ${String(e)}`), "err");
                      }
                    }}
                    className="text-[#ef4444] hover:underline shrink-0"
                  >
                    {tr("吊销", "Revoke")}
                  </button>
                </div>
              ))}
            </div>
          )}

          {onlineNodes.length === 0 &&
            profiles.length === 0 &&
            activeDials.length === 0 &&
            authorizedOffline.length === 0 && (
              <div className="p-2.5 rounded-lg border border-[var(--border)] bg-[var(--bg)] text-[var(--muted)] flex items-center justify-between gap-2">
                <span>{tr("暂无已配对节点", "No paired nodes yet")}</span>
                <button
                  type="button"
                  onClick={() => setView("pairing")}
                  className="text-[var(--primary)] font-medium hover:underline"
                >
                  {tr("去配对", "Go pair")}
                </button>
              </div>
            )}
        </div>
      )}

      {/* Collapsible Network & Relay Settings */}
      {settingsOpen && (
        <div className="p-2.5 rounded-lg border border-[var(--border)] bg-[var(--bg)] space-y-2">
          <div>
            <label className="text-[var(--muted)] block mb-1">{tr("选路策略", "Routing policy")}</label>
            <select
              value={settingsDraft.routing_policy}
              onChange={(e) =>
                setSettingsDraft((s) => ({
                  ...s,
                  routing_policy: e.target.value as MeshRoutingPolicy,
                }))
              }
              className="w-full px-2 py-1.5 rounded border border-[var(--border)] bg-[var(--card)] text-[var(--fg)]"
            >
              <option value="auto">{tr("自动双轨：LAN → iroh 打洞 → 自建中继 → 官方中继", "Auto dual-track: LAN → iroh hole-punch → self-hosted relay → official relay")}</option>
              <option value="relay_only">{tr("仅自建中继（路线 A · 禁 UDP/严苛企业网）", "Self-hosted relay only (route A · no UDP / strict corp networks)")}</option>
              <option value="iroh_only" disabled={!irohAvailable}>
                {tr(`仅 iroh 免服务器（路线 B${!irohAvailable ? " · 当前未启用" : ""}）`, `iroh only, no server (route B${!irohAvailable ? " · not enabled" : ""})`)}
              </option>
              <option value="lan_only">{tr("仅局域网（禁用所有外网穿透与中继）", "LAN only (disable all WAN traversal and relay)")}</option>
            </select>
          </div>
          <div>
            <label className="text-[var(--muted)] block mb-1">{tr("中继模式", "Relay mode")}</label>
            <div className="grid grid-cols-2 gap-1.5 mb-1.5">
              <button
                type="button"
                onClick={() => setSettingsDraft((s) => ({ ...s, relay_mode: "default" }))}
                className={`py-1 rounded border ${
                  settingsDraft.relay_mode === "default"
                    ? "bg-[var(--primary)] text-white border-[var(--primary)] font-medium"
                    : "bg-[var(--card)] text-[var(--fg)] border-[var(--border)]"
                }`}
              >
                {tr("官方默认", "Official default")}
              </button>
              <button
                type="button"
                onClick={() => setSettingsDraft((s) => ({ ...s, relay_mode: "custom" }))}
                className={`py-1 rounded border ${
                  settingsDraft.relay_mode === "custom"
                    ? "bg-[var(--primary)] text-white border-[var(--primary)] font-medium"
                    : "bg-[var(--card)] text-[var(--fg)] border-[var(--border)]"
                }`}
              >
                {tr("自建 agora-relay", "Self-hosted agora-relay")}
              </button>
            </div>
            {settingsDraft.relay_mode === "custom" && (
              <div className="space-y-1.5">
                <input
                  value={settingsDraft.custom_relay_url ?? ""}
                  onChange={(e) =>
                    setSettingsDraft((s) => ({ ...s, custom_relay_url: e.target.value }))
                  }
                  placeholder="https://relay.yourdomain.com"
                  className="w-full px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-[var(--fg)] font-mono focus:outline-none focus:border-[var(--primary)]"
                />
                <input
                  type="password"
                  value={settingsDraft.relay_auth_key ?? ""}
                  onChange={(e) =>
                    setSettingsDraft((s) => ({
                      ...s,
                      relay_auth_key: e.target.value || null,
                      clear_relay_auth_key: false,
                    }))
                  }
                  placeholder={
                    settingsDraft.has_relay_auth_key
                      ? tr("已配置密钥（留空保留原密钥）", "Key configured (leave blank to keep)")
                      : tr("中继密钥 AGORA_RELAY_AUTH_KEY（可选）", "Relay key AGORA_RELAY_AUTH_KEY (optional)")
                  }
                  className="w-full px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-[var(--fg)] font-mono focus:outline-none focus:border-[var(--primary)]"
                />
                {settingsDraft.has_relay_auth_key && (
                  <label className="inline-flex items-center gap-1.5 text-[var(--muted)]">
                    <input
                      type="checkbox"
                      checked={Boolean(settingsDraft.clear_relay_auth_key)}
                      onChange={(e) =>
                        setSettingsDraft((s) => ({
                          ...s,
                          clear_relay_auth_key: e.target.checked,
                        }))
                      }
                      className="accent-[var(--primary)] shrink-0"
                    />
                    {tr("清除已保存的中继密钥", "Clear saved relay key")}
                  </label>
                )}
                <input
                  value={settingsDraft.relay_proxy_url ?? ""}
                  onChange={(e) =>
                    setSettingsDraft((s) => ({
                      ...s,
                      relay_proxy_url: e.target.value.trim() || null,
                    }))
                  }
                  placeholder={tr("被连方中继代理（如 direct / system / http://127.0.0.1:7890）", "Peer relay proxy (e.g. direct / system / http://127.0.0.1:7890)")}
                  className="w-full px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-[var(--fg)] font-mono focus:outline-none focus:border-[var(--primary)]"
                />
              </div>
            )}
          </div>
          <label className="flex items-center justify-between gap-2 text-[var(--fg)]">
            <span className="min-w-0">
              {tr("启用 iroh P2P 打洞", "Enable iroh P2P hole-punching")}{" "}
              <span className="text-[var(--muted)]">
                ({irohAvailable ? tr("已就绪", "ready") : tr("当前构建未启用 feature", "not enabled in this build")})
              </span>
            </span>
            <input
              type="checkbox"
              disabled={!irohAvailable}
              checked={irohAvailable && settingsDraft.iroh_enabled}
              onChange={(e) =>
                setSettingsDraft((s) => ({ ...s, iroh_enabled: e.target.checked }))
              }
              className="accent-[var(--primary)] shrink-0 disabled:opacity-45"
            />
          </label>
          <div className="flex gap-1.5 pt-0.5">
            <button
              type="button"
              disabled={savingSettings}
              onClick={handleSaveSettings}
              className="flex-1 py-1.5 rounded bg-[var(--primary)] text-white font-medium disabled:opacity-50"
            >
              {savingSettings ? tr("保存中…", "Saving…") : tr("保存设置", "Save settings")}
            </button>
            <button
              type="button"
              onClick={onRefreshMesh}
              className="px-2.5 py-1.5 rounded border border-[var(--border)] bg-[var(--card)] text-[var(--fg)] inline-flex items-center gap-1"
            >
              <RefreshCw className="w-3 h-3" />
            </button>
          </div>
        </div>
      )}

      {hint && (
        <div
          className={`px-2 py-1.5 rounded border ${
            hint.tone === "err"
              ? "border-[#ef4444]/45 bg-[#ef4444]/10 text-[var(--fg)]"
              : hint.tone === "warn"
                ? "border-[#f59e0b]/45 bg-[#f59e0b]/10 text-[var(--fg)]"
                : "border-[#22c55e]/45 bg-[#22c55e]/10 text-[var(--fg)]"
          }`}
        >
          {hint.text}
        </div>
      )}

      {skillDiffSection}
    </div>
  );
}
