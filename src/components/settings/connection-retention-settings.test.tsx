import { fireEvent, render, screen, waitFor } from "@testing-library/react"
import { NextIntlClientProvider } from "next-intl"
import { beforeEach, describe, expect, it, vi } from "vitest"
import enMessages from "@/i18n/messages/en.json"
import {
  getConnectionRetentionSettings,
  updateConnectionRetentionSettings,
} from "@/lib/api"
import { ConnectionRetentionSettingsSection } from "./connection-retention-settings"

vi.mock("@/lib/api", () => ({
  getConnectionRetentionSettings: vi.fn(),
  updateConnectionRetentionSettings: vi.fn(),
}))
vi.mock("sonner", () => ({ toast: { success: vi.fn() } }))
const copy = enMessages.ConnectionRetentionSettings
function renderSettings() {
  return render(
    <NextIntlClientProvider locale="en" messages={enMessages}>
      <ConnectionRetentionSettingsSection />
    </NextIntlClientProvider>
  )
}
describe("connection retention settings", () => {
  beforeEach(() => {
    vi.resetAllMocks()
    vi.mocked(getConnectionRetentionSettings).mockResolvedValue({
      retention_secs: 86400,
    })
    vi.mocked(updateConnectionRetentionSettings).mockImplementation(
      async (settings) => settings
    )
  })
  it("loads 24 hours and saves a duration in seconds including immediate release", async () => {
    renderSettings()
    const input = screen.getByLabelText(copy.hours)
    await waitFor(() => expect(input).toBeEnabled())
    expect(input).toHaveValue(24)
    fireEvent.change(input, { target: { value: "0.5" } })
    fireEvent.click(screen.getByRole("button", { name: copy.save }))
    await waitFor(() =>
      expect(updateConnectionRetentionSettings).toHaveBeenCalledWith({
        retention_secs: 1800,
      })
    )
    await waitFor(() => expect(input).toBeEnabled())
    fireEvent.change(input, { target: { value: "0" } })
    fireEvent.click(screen.getByRole("button", { name: copy.save }))
    await waitFor(() =>
      expect(updateConnectionRetentionSettings).toHaveBeenCalledWith({
        retention_secs: 0,
      })
    )
  })
  it("round-trips a stored whole-second duration without floating-point rejection", async () => {
    vi.mocked(getConnectionRetentionSettings).mockResolvedValue({
      retention_secs: 1001,
    })
    renderSettings()
    const save = await screen.findByRole("button", { name: copy.save })
    expect(save).toBeEnabled()
    fireEvent.click(save)
    await waitFor(() =>
      expect(updateConnectionRetentionSettings).toHaveBeenCalledWith({
        retention_secs: 1001,
      })
    )
  })
  it.each(["", "-1", "721", "0.0001"])(
    "rejects invalid duration %s",
    async (value) => {
      renderSettings()
      const input = screen.getByLabelText(copy.hours)
      await waitFor(() => expect(input).toBeEnabled())
      fireEvent.change(input, { target: { value } })
      expect(screen.getByRole("button", { name: copy.save })).toBeDisabled()
      expect(screen.getByRole("alert")).toHaveTextContent(copy.invalid)
      expect(updateConnectionRetentionSettings).not.toHaveBeenCalled()
    }
  )
  it("never saves defaults over a failed load and offers retry", async () => {
    vi.mocked(getConnectionRetentionSettings).mockRejectedValueOnce(
      new Error("offline")
    )
    renderSettings()
    await screen.findByText("offline")
    expect(screen.getByLabelText(copy.hours)).toBeDisabled()
    expect(updateConnectionRetentionSettings).not.toHaveBeenCalled()
    fireEvent.click(screen.getByRole("button", { name: copy.retry }))
    await waitFor(() => expect(screen.getByLabelText(copy.hours)).toBeEnabled())
  })
  it("surfaces a failed save and allows another attempt", async () => {
    vi.mocked(updateConnectionRetentionSettings).mockRejectedValueOnce(
      new Error("write failed")
    )
    renderSettings()
    await waitFor(() => expect(screen.getByLabelText(copy.hours)).toBeEnabled())
    fireEvent.click(screen.getByRole("button", { name: copy.save }))
    await screen.findByText("write failed")
    expect(screen.getByRole("button", { name: copy.save })).toBeEnabled()
  })
})
