import { fireEvent, render, screen, waitFor } from "@testing-library/react"
import { NextIntlClientProvider } from "next-intl"
import { beforeEach, expect, it, vi } from "vitest"
import messages from "@/i18n/messages/en.json"
import {
  getConnectionPrewarmSettings,
  updateConnectionPrewarmSettings,
} from "@/lib/api"
import { ConnectionPrewarmSettingsSection } from "./connection-prewarm-settings"

vi.mock("@/lib/api", () => ({
  getConnectionPrewarmSettings: vi.fn(),
  updateConnectionPrewarmSettings: vi.fn(),
}))
vi.mock("sonner", () => ({ toast: { success: vi.fn() } }))
const defaults = {
  enabled: true,
  startup_workspaces: true,
  agents: [
    "codex",
    "open_code",
    "code_buddy",
    "deepseek",
    "custom:atlas",
  ] as import("@/lib/types").AgentType[],
  per_key: 1,
  max_connections: 15,
  idle_secs: 900,
  concurrency: 2,
}
beforeEach(() => {
  vi.resetAllMocks()
  vi.mocked(getConnectionPrewarmSettings).mockResolvedValue(defaults)
  vi.mocked(updateConnectionPrewarmSettings).mockImplementation(async (v) => v)
})
function show() {
  return render(
    <NextIntlClientProvider locale="en" messages={messages}>
      <ConnectionPrewarmSettingsSection />
    </NextIntlClientProvider>
  )
}
it.each([
  ["Codex", "codex"],
  ["OpenCode", "open_code"],
  ["CodeBuddy", "code_buddy"],
  ["DeepSeek Harness", "deepseek"],
  ["Atlas", "custom:atlas"],
])("loads and saves %s using its wire identifier", async (label, agentType) => {
  show()
  const checkbox = await screen.findByRole("checkbox", { name: label })
  await waitFor(() => expect(checkbox).toBeEnabled())
  expect(checkbox).toBeChecked()
  fireEvent.click(checkbox)
  fireEvent.click(screen.getByRole("button", { name: "Save" }))
  await waitFor(() =>
    expect(updateConnectionPrewarmSettings).toHaveBeenLastCalledWith({
      ...defaults,
      agents: defaults.agents.filter((agent) => agent !== agentType),
    })
  )
  await waitFor(() => expect(checkbox).toBeEnabled())
  fireEvent.click(checkbox)
  fireEvent.click(screen.getByRole("button", { name: "Save" }))
  await waitFor(() =>
    expect(updateConnectionPrewarmSettings).toHaveBeenLastCalledWith({
      ...defaults,
      agents: [
        ...defaults.agents.filter((agent) => agent !== agentType),
        agentType,
      ],
    })
  )
})
it("omits spare retention and preserves the backend value on save", async () => {
  vi.mocked(getConnectionPrewarmSettings).mockResolvedValueOnce({
    ...defaults,
    idle_secs: 1800,
  })
  show()
  const enabled = await screen.findByRole("switch", {
    name: "Prepare Agent connections in advance",
  })
  await waitFor(() => expect(enabled).toBeEnabled())
  fireEvent.click(screen.getByText("Advanced: resource usage"))
  expect(
    screen.queryByLabelText("Unused connection retention (minutes)")
  ).not.toBeInTheDocument()
  expect(screen.getAllByRole("spinbutton")).toHaveLength(3)
  fireEvent.click(enabled)
  fireEvent.click(screen.getByRole("button", { name: "Save" }))
  await waitFor(() =>
    expect(updateConnectionPrewarmSettings).toHaveBeenCalledWith({
      ...defaults,
      enabled: false,
      idle_secs: 1800,
    })
  )
})
it("rejects per-key capacity above the total", async () => {
  show()
  const total = await screen.findByLabelText("Total spare connection limit")
  await waitFor(() => expect(total).toBeEnabled())
  fireEvent.change(total, { target: { value: "1" } })
  fireEvent.change(
    screen.getByLabelText("Spare blank sessions per project / Agent"),
    { target: { value: "2" } }
  )
  expect(screen.getByRole("button", { name: "Save" })).toBeDisabled()
})
it("does not overwrite persisted settings when loading fails", async () => {
  vi.mocked(getConnectionPrewarmSettings).mockRejectedValueOnce(
    new Error("offline")
  )
  show()
  await screen.findByText("offline")
  expect(updateConnectionPrewarmSettings).not.toHaveBeenCalled()
  fireEvent.click(screen.getByRole("button", { name: "Retry" }))
  await waitFor(() =>
    expect(
      screen.getByRole("switch", {
        name: "Prepare Agent connections in advance",
      })
    ).toBeEnabled()
  )
})

it("saves startup and Agent choices without changing resource limits", async () => {
  show()
  const startup = await screen.findByRole("switch", {
    name: "Prewarm common workspaces when Server starts",
  })
  await waitFor(() => expect(startup).toBeEnabled())
  fireEvent.click(startup)
  fireEvent.click(screen.getByRole("checkbox", { name: "Atlas" }))
  fireEvent.click(screen.getByRole("button", { name: "Save" }))
  await waitFor(() =>
    expect(updateConnectionPrewarmSettings).toHaveBeenCalledWith({
      ...defaults,
      startup_workspaces: false,
      agents: defaults.agents.filter((agent) => agent !== "custom:atlas"),
    })
  )
})

it("keeps resource limits collapsed by default", async () => {
  show()
  await screen.findByRole("checkbox", { name: "Codex" })
  const advanced = screen
    .getByText("Advanced: resource usage")
    .closest("details")
  expect(advanced).not.toHaveAttribute("open")
})

it("restores recommended limits while preserving Agent and startup choices", async () => {
  vi.mocked(getConnectionPrewarmSettings).mockResolvedValueOnce({
    ...defaults,
    startup_workspaces: false,
    agents: ["codex"],
    per_key: 3,
    max_connections: 10,
    concurrency: 1,
  })
  show()
  const advanced = screen
    .getByText("Advanced: resource usage")
    .closest("details")!
  fireEvent.click(advanced.querySelector("summary")!)
  const reset = await screen.findByRole("button", {
    name: "Use recommended resource limits",
  })
  await waitFor(() => expect(reset).toBeEnabled())
  fireEvent.click(reset)
  fireEvent.click(screen.getByRole("button", { name: "Save" }))
  await waitFor(() =>
    expect(updateConnectionPrewarmSettings).toHaveBeenCalledWith({
      ...defaults,
      startup_workspaces: false,
      agents: ["codex"],
    })
  )
})
