"use client"

import { useCallback, useEffect, useState } from "react"
import { Loader2, Zap } from "lucide-react"
import { useTranslations } from "next-intl"
import { toast } from "sonner"
import {
  SettingsError,
  SettingsSection,
} from "@/components/shared/settings-section"
import { Button } from "@/components/ui/button"
import { Checkbox } from "@/components/ui/checkbox"
import { Input } from "@/components/ui/input"
import { Switch } from "@/components/ui/switch"
import {
  getConnectionPrewarmSettings,
  updateConnectionPrewarmSettings,
  type ConnectionPrewarmSettings,
} from "@/lib/api"
import { toErrorMessage } from "@/lib/app-error"
import { PREWARM_AGENTS } from "@/lib/connection-prewarm"

export function ConnectionPrewarmSettingsSection() {
  const t = useTranslations("ConnectionPrewarmSettings")
  const [settings, setSettings] = useState<ConnectionPrewarmSettings | null>(
    null
  )
  const [fields, setFields] = useState({
    per_key: "1",
    max_connections: "15",
    minutes: "15",
    concurrency: "2",
  })
  const [busy, setBusy] = useState(true)
  const [error, setError] = useState<string | null>(null)
  const load = useCallback(
    () =>
      getConnectionPrewarmSettings()
        .then((value) => {
          setError(null)
          setSettings(value)
          setFields({
            per_key: String(value.per_key),
            max_connections: String(value.max_connections),
            minutes: String(value.idle_secs / 60),
            concurrency: String(value.concurrency),
          })
        })
        .catch((err: unknown) => setError(toErrorMessage(err)))
        .finally(() => setBusy(false)),
    []
  )
  useEffect(() => {
    void load()
  }, [load])
  const perKey = Number(fields.per_key)
  const max = Number(fields.max_connections)
  const concurrency = Number(fields.concurrency)
  const seconds = Math.round(Number(fields.minutes) * 60)
  const valid =
    Object.values(fields).every((v) => v.trim() !== "") &&
    Number.isInteger(perKey) &&
    perKey >= 1 &&
    perKey <= 3 &&
    Number.isInteger(max) &&
    max >= perKey &&
    max <= 20 &&
    Number.isInteger(concurrency) &&
    concurrency >= 1 &&
    concurrency <= 4 &&
    concurrency <= max &&
    Number.isSafeInteger(seconds) &&
    seconds >= 60 &&
    seconds <= 86400 &&
    Math.abs(Number(fields.minutes) * 60 - seconds) < 1e-6
  const save = async () => {
    if (!settings || !valid || busy) return
    setBusy(true)
    setError(null)
    try {
      setSettings(
        await updateConnectionPrewarmSettings({
          enabled: settings.enabled,
          agents: settings.agents,
          startup_workspaces: settings.startup_workspaces,
          per_key: perKey,
          max_connections: max,
          concurrency,
          idle_secs: seconds,
        })
      )
      toast.success(t("saved"))
    } catch (err) {
      setError(toErrorMessage(err))
    } finally {
      setBusy(false)
    }
  }
  return (
    <SettingsSection
      icon={Zap}
      title={t("title")}
      description={t("description")}
    >
      {error && <SettingsError>{error}</SettingsError>}
      <div className="flex items-center justify-between gap-3">
        <label htmlFor="connection-prewarm-enabled" className="text-xs">
          {t("enabled")}
        </label>
        <Switch
          id="connection-prewarm-enabled"
          checked={settings?.enabled ?? false}
          disabled={!settings || busy}
          onCheckedChange={(enabled) =>
            setSettings((value) => value && { ...value, enabled })
          }
        />
      </div>
      <div className="flex items-center justify-between gap-3">
        <label htmlFor="connection-prewarm-startup" className="text-xs">
          {t("startup")}
        </label>
        <Switch
          id="connection-prewarm-startup"
          checked={settings?.startup_workspaces ?? true}
          disabled={!settings || busy || !settings.enabled}
          onCheckedChange={(startup_workspaces) =>
            setSettings((value) => value && { ...value, startup_workspaces })
          }
        />
      </div>
      <p className="text-xs text-muted-foreground">{t("startupHelp")}</p>
      <fieldset
        disabled={!settings || busy || !settings.enabled}
        className="space-y-2"
      >
        <legend className="mb-2 text-xs font-medium">{t("agents")}</legend>
        <div className="flex flex-wrap gap-x-5 gap-y-3">
          {PREWARM_AGENTS.map((agent) => (
            <label key={agent.type} className="flex items-center gap-2 text-xs">
              <Checkbox
                checked={settings?.agents.includes(agent.type) ?? false}
                onCheckedChange={(checked) =>
                  setSettings(
                    (value) =>
                      value && {
                        ...value,
                        agents:
                          checked === true
                            ? [...value.agents, agent.type]
                            : value.agents.filter(
                                (type) => type !== agent.type
                              ),
                      }
                  )
                }
              />
              {agent.label}
            </label>
          ))}
        </div>
      </fieldset>
      <p className="text-xs text-muted-foreground">{t("agentsHelp")}</p>
      <details className="space-y-3">
        <summary className="cursor-pointer text-xs font-medium">
          {t("advanced")}
        </summary>
        <p className="text-xs text-muted-foreground">{t("advancedHelp")}</p>
        <Button
          size="sm"
          variant="outline"
          disabled={!settings || busy}
          onClick={() =>
            setFields({
              per_key: "1",
              max_connections: "15",
              minutes: "15",
              concurrency: "2",
            })
          }
        >
          {t("restoreDefaults")}
        </Button>
        <div className="grid gap-3 sm:grid-cols-2">
          {(
            [
              ["per_key", "perKey", 1, 3],
              ["max_connections", "maxConnections", 1, 20],
              ["minutes", "minutes", 1, 1440],
              ["concurrency", "concurrency", 1, 4],
            ] as const
          ).map(([key, label, min, maxValue]) => (
            <div key={key} className="flex items-center justify-between gap-3">
              <label htmlFor={`prewarm-${key}`} className="text-xs">
                {t(label)}
              </label>
              <Input
                id={`prewarm-${key}`}
                type="number"
                min={min}
                max={maxValue}
                step={key === "minutes" ? "any" : 1}
                value={fields[key]}
                disabled={!settings || busy}
                onChange={(e) =>
                  setFields((value) => ({ ...value, [key]: e.target.value }))
                }
                className="w-24"
              />
            </div>
          ))}
        </div>
      </details>
      {settings && !valid && (
        <p role="alert" className="text-xs text-destructive">
          {t("invalid")}
        </p>
      )}
      <Button
        size="sm"
        disabled={busy || (!!settings && !valid)}
        onClick={() => {
          if (!settings) setBusy(true)
          void (settings ? save() : load())
        }}
      >
        {busy && <Loader2 className="size-3.5 animate-spin" />}
        {t(settings ? "save" : "retry")}
      </Button>
    </SettingsSection>
  )
}
