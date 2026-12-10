import { render, waitFor } from "@testing-library/react"
import { beforeEach, expect, it, vi } from "vitest"
import { acpPrewarm } from "@/lib/api"
import { ConnectionPrewarm } from "./connection-prewarm"

const state = vi.hoisted(() => ({
  folder: { path: "D:/project", default_agent_type: "codex" },
  tab: { agentType: "custom:atlas", workingDir: "D:/worktree" },
}))
vi.mock("@/lib/api", () => ({ acpPrewarm: vi.fn(async () => {}) }))
vi.mock("@/contexts/active-folder-context", () => ({
  useActiveFolder: () => ({ activeFolder: state.folder }),
}))
vi.mock("@/stores/tab-store", () => ({
  useTabStore: (selector: (v: unknown) => unknown) =>
    selector({ activeTabId: "a", tabs: [{ id: "a", ...state.tab }] }),
}))
vi.mock("@/hooks/use-acp-agents", () => ({
  useAcpAgents: () => ({
    fresh: true,
    agents: [{ agent_type: "codex", available: true, enabled: true }],
  }),
}))
vi.mock("@/lib/selector-prefs-storage", () => ({
  getSavedPrefsForConnect: () => ({
    modeId: "plan",
    configValues: { model: "m" },
  }),
}))
beforeEach(() => vi.clearAllMocks())
it("prefills only the selected agent in its actual worktree", async () => {
  render(<ConnectionPrewarm />)
  await waitFor(() =>
    expect(acpPrewarm).toHaveBeenCalledWith(
      "custom:atlas",
      "D:/worktree",
      "plan",
      { model: "m" }
    )
  )
  expect(acpPrewarm).toHaveBeenCalledTimes(1)
})
it("refreshes after settings are saved", async () => {
  render(<ConnectionPrewarm />)
  await waitFor(() => expect(acpPrewarm).toHaveBeenCalledTimes(1))
  window.dispatchEvent(new Event("codeg:prewarm-settings-changed"))
  await waitFor(() => expect(acpPrewarm).toHaveBeenCalledTimes(2))
})
