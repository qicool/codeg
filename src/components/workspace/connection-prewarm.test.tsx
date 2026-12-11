import { act, render, waitFor } from "@testing-library/react"
import { beforeEach, afterEach, expect, it, vi } from "vitest"
import { acpPrewarm } from "@/lib/api"
import { ConnectionPrewarm } from "./connection-prewarm"

const state = vi.hoisted(() => ({
  folder: { path: "D:/project", default_agent_type: "codex" },
  tab: { agentType: "custom:atlas", workingDir: "D:/worktree" },
  extraAgents: [] as string[],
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
    agents: [
      { agent_type: "codex", available: true, enabled: true },
      { agent_type: "custom:atlas", available: true, enabled: true },
      { agent_type: "deepseek", available: true, enabled: false },
      ...["open_code", "code_buddy"].map((agent_type) => ({
        agent_type,
        available: state.extraAgents.includes(agent_type),
        enabled: true,
      })),
      { agent_type: "claude_code", available: true, enabled: true },
    ],
  }),
}))
vi.mock("@/lib/selector-prefs-storage", () => ({
  getSavedPrefsForConnect: () => ({
    modeId: "plan",
    configValues: { model: "m" },
  }),
}))
beforeEach(() => {
  vi.clearAllMocks()
  state.extraAgents = []
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    value: "visible",
  })
})
afterEach(() => vi.useRealTimers())
it.each(["open_code", "code_buddy"])(
  "prewarms an available %s using its wire identifier",
  async (agentType) => {
    state.extraAgents = [agentType]
    render(<ConnectionPrewarm />)
    await waitFor(() =>
      expect(acpPrewarm).toHaveBeenCalledWith(agentType, "D:/worktree")
    )
    expect(acpPrewarm).toHaveBeenCalledTimes(3)
  }
)
it("prefills eligible Agents in the actual worktree with the selected Agent first", async () => {
  render(<ConnectionPrewarm />)
  await waitFor(() =>
    expect(acpPrewarm).toHaveBeenCalledWith("custom:atlas", "D:/worktree")
  )
  expect(acpPrewarm).toHaveBeenNthCalledWith(1, "custom:atlas", "D:/worktree")
  expect(acpPrewarm).toHaveBeenNthCalledWith(2, "codex", "D:/worktree")
  expect(acpPrewarm).toHaveBeenCalledTimes(2)
})
it("refreshes after settings are saved", async () => {
  render(<ConnectionPrewarm />)
  await waitFor(() => expect(acpPrewarm).toHaveBeenCalledTimes(2))
  window.dispatchEvent(new Event("codeg:prewarm-settings-changed"))
  await waitFor(() => expect(acpPrewarm).toHaveBeenCalledTimes(4))
})

it("replenishes periodically and clears timers on unmount", async () => {
  vi.useFakeTimers()
  const view = render(<ConnectionPrewarm />)
  await act(() => vi.advanceTimersByTimeAsync(250))
  expect(acpPrewarm).toHaveBeenCalledTimes(2)
  await act(() => vi.advanceTimersByTimeAsync(30_000))
  expect(acpPrewarm).toHaveBeenCalledTimes(4)
  view.unmount()
  await act(() => vi.advanceTimersByTimeAsync(30_000))
  expect(acpPrewarm).toHaveBeenCalledTimes(4)
})

it("does not let a hidden browser tab override the active directory", async () => {
  vi.useFakeTimers()
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    value: "hidden",
  })
  render(<ConnectionPrewarm />)
  await act(() => vi.advanceTimersByTimeAsync(30_000))
  expect(acpPrewarm).not.toHaveBeenCalled()
})
