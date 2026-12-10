"use client"

import { useCallback, useEffect, useState } from "react"
import { Clock, Loader2 } from "lucide-react"
import { useTranslations } from "next-intl"
import { toast } from "sonner"
import {
  SettingsError,
  SettingsSection,
} from "@/components/shared/settings-section"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import {
  getConnectionRetentionSettings,
  updateConnectionRetentionSettings,
} from "@/lib/api"
import { toErrorMessage } from "@/lib/app-error"

export function ConnectionRetentionSettingsSection() {
  const t = useTranslations("ConnectionRetentionSettings")
  const [hours, setHours] = useState("24")
  const [loaded, setLoaded] = useState(false)
  const [loading, setLoading] = useState(true)
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const load = useCallback(
    () =>
      getConnectionRetentionSettings()
        .then((settings) => {
          setHours(String(settings.retention_secs / 3600))
          setLoaded(true)
          setError(null)
        })
        .catch((err: unknown) => setError(toErrorMessage(err)))
        .finally(() => setLoading(false)),
    []
  )
  useEffect(() => {
    void load()
  }, [load])

  const rawSeconds = Number(hours) * 3600
  const seconds = Math.round(rawSeconds)
  const valid =
    hours.trim() !== "" &&
    Number.isSafeInteger(seconds) &&
    Math.abs(rawSeconds - seconds) < 1e-6 &&
    rawSeconds >= 0 &&
    seconds >= 0 &&
    seconds <= 2592000
  const save = async () => {
    if (!loaded || !valid || saving) return
    setSaving(true)
    setError(null)
    try {
      const settings = await updateConnectionRetentionSettings({
        retention_secs: seconds,
      })
      setHours(String(settings.retention_secs / 3600))
      toast.success(t("saved"))
    } catch (err) {
      setError(toErrorMessage(err))
    } finally {
      setSaving(false)
    }
  }
  return (
    <SettingsSection
      icon={Clock}
      title={t("title")}
      description={t("description")}
    >
      {error && <SettingsError>{error}</SettingsError>}
      <div className="flex flex-wrap items-center gap-3">
        <label htmlFor="connection-retention-hours" className="text-xs">
          {t("hours")}
        </label>
        <Input
          id="connection-retention-hours"
          type="number"
          min={0}
          max={720}
          step="any"
          value={hours}
          onChange={(event) => setHours(event.target.value)}
          disabled={!loaded || saving}
          aria-invalid={loaded && !valid}
          className="w-28"
        />
        <Button
          size="sm"
          onClick={() => {
            if (loaded) {
              void save()
            } else {
              setLoading(true)
              setError(null)
              void load()
            }
          }}
          disabled={loading || saving || (loaded && !valid)}
        >
          {(loading || saving) && <Loader2 className="size-3.5 animate-spin" />}
          {loaded ? t("save") : t("retry")}
        </Button>
      </div>
      {loaded && !valid && (
        <p role="alert" className="text-xs text-destructive">
          {t("invalid")}
        </p>
      )}
    </SettingsSection>
  )
}
