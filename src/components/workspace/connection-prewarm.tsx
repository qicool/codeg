"use client"

import { useEffect } from "react"
import { useActiveFolder } from "@/contexts/active-folder-context"
import { useAcpAgents } from "@/hooks/use-acp-agents"
import { acpPrewarm } from "@/lib/api"
import { resolveDefaultAgent } from "@/lib/resolve-default-agent"
import { getSavedPrefsForConnect } from "@/lib/selector-prefs-storage"
import { useTabStore } from "@/stores/tab-store"

/** One active project only; the backend owns limits, expiry and deduplication. */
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
      const prefs = getSavedPrefsForConnect(agentType)
      void acpPrewarm(agentType, cwd, prefs.modeId, prefs.configValues).catch(
        () => {
          // Background prefill must never interrupt normal connection/auth flows.
        }
      )
    }
    const timer = window.setTimeout(prefill, 250)
    window.addEventListener("codeg:prewarm-settings-changed", prefill)
    window.addEventListener("focus", prefill)
    return () => {
      window.clearTimeout(timer)
      window.removeEventListener("codeg:prewarm-settings-changed", prefill)
      window.removeEventListener("focus", prefill)
    }
  }, [agentType, cwd, fresh, isChat, agents])
  return null
}
