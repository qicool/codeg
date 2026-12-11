"use client"

import { useEffect } from "react"
import { useActiveFolder } from "@/contexts/active-folder-context"
import { useAcpAgents } from "@/hooks/use-acp-agents"
import { acpPrewarm } from "@/lib/api"
import { PREWARM_AGENTS } from "@/lib/connection-prewarm"
import { resolveDefaultAgent } from "@/lib/resolve-default-agent"
import { useTabStore } from "@/stores/tab-store"

/** Active directory gets priority; the backend owns eligibility and pool limits. */
export function ConnectionPrewarm() {
  const { activeFolder } = useActiveFolder()
  const tab = useTabStore((s) => s.tabs.find((t) => t.id === s.activeTabId))
  const { agents, fresh } = useAcpAgents()
  const agentType =
    tab?.agentType ??
    resolveDefaultAgent({
      folderDefault: activeFolder?.default_agent_type ?? null,
      inherit: null,
      sortedTypes: agents
        .filter((a) => a.enabled && a.available)
        .map((a) => a.agent_type),
      fresh,
    }).agentType
  const cwd = tab?.workingDir ?? activeFolder?.path
  const isChat = activeFolder?.kind === "chat"

  useEffect(() => {
    if (!fresh || !cwd || isChat) return
    const prefill = () => {
      if (document.visibilityState === "hidden") return
      const eligible = agents
        .filter(
          (agent) =>
            agent.enabled &&
            agent.available &&
            PREWARM_AGENTS.some(
              (supported) => supported.type === agent.agent_type
            )
        )
        .sort(
          (a, b) =>
            Number(b.agent_type === agentType) -
            Number(a.agent_type === agentType)
        )
      for (const agent of eligible) {
        void acpPrewarm(agent.agent_type, cwd).catch(() => {
          // Background prefill must never interrupt normal connection/auth flows.
        })
      }
    }
    const timer = window.setTimeout(prefill, 250)
    const interval = window.setInterval(prefill, 30_000)
    window.addEventListener("codeg:prewarm-settings-changed", prefill)
    window.addEventListener("focus", prefill)
    document.addEventListener("visibilitychange", prefill)
    return () => {
      window.clearTimeout(timer)
      window.clearInterval(interval)
      window.removeEventListener("codeg:prewarm-settings-changed", prefill)
      window.removeEventListener("focus", prefill)
      document.removeEventListener("visibilitychange", prefill)
    }
  }, [agentType, cwd, fresh, isChat, agents])
  return null
}
