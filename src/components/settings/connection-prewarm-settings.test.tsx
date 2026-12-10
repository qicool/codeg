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
  per_key: 1,
  max_connections: 5,
  idle_secs: 900,
  concurrency: 1,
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
it("loads defaults and saves all pool limits in seconds", async () => {
  show()
  const minutes = await screen.findByLabelText(
    "Unused connection retention (minutes)"
  )
  await waitFor(() => expect(minutes).toBeEnabled())
  expect(minutes).toHaveValue(15)
  fireEvent.change(minutes, { target: { value: "30" } })
  fireEvent.click(screen.getByRole("switch"))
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
    screen.getByLabelText("Spare connections per project / Agent"),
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
  await waitFor(() => expect(screen.getByRole("switch")).toBeEnabled())
})
