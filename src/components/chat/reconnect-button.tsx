"use client"

/**
 * "Reconnect" for the connection held under one key, wherever it is offered:
 * the composer's connection popover, and a notice about a stop the agent
 * hasn't answered.
 */

import { useCallback, useRef, useState } from "react"
import { RefreshCw } from "lucide-react"
import { useTranslations } from "next-intl"

import { Button } from "@/components/ui/button"
import { useAcpActions } from "@/contexts/acp-connections-context"
import { cn } from "@/lib/utils"

export interface ReconnectControl {
  pending: boolean
  start: () => void
}

/** Reconnects the connection at `contextKey`; `pending` until it is back. */
export function useReconnect(contextKey: string | null): ReconnectControl {
  const { reconnect } = useAcpActions()
  const [pending, setPending] = useState(false)
  const pendingRef = useRef(false)
  const start = useCallback(() => {
    if (!contextKey || pendingRef.current) return
    pendingRef.current = true
    setPending(true)
    void reconnect(contextKey)
      .catch(() => {
        // connect() notifies its own failures (with the agent-settings
        // action); the status icon flipping to `error` is the local signal.
      })
      .finally(() => {
        pendingRef.current = false
        setPending(false)
      })
  }, [reconnect, contextKey])
  return { pending, start }
}

export function ReconnectButton({
  control,
  disabled = false,
  className,
  iconOnly = false,
  title,
}: {
  control: ReconnectControl
  disabled?: boolean
  className?: string
  iconOnly?: boolean
  title?: string
}) {
  const t = useTranslations("Folder.statusBar.connection")
  return (
    <Button
      type="button"
      size="xs"
      variant="outline"
      className={cn(iconOnly && "size-6 shrink-0 p-0", className)}
      aria-label={control.pending ? t("reconnecting") : t("reconnect")}
      aria-busy={control.pending}
      title={control.pending ? t("reconnecting") : (title ?? t("reconnect"))}
      disabled={disabled || control.pending}
      onClick={control.start}
    >
      <RefreshCw className={cn(control.pending && "animate-spin")} />
      {!iconOnly && (control.pending ? t("reconnecting") : t("reconnect"))}
    </Button>
  )
}

/** What a reconnect costs while the agent is at work. */
export function ReconnectInterrupts() {
  const t = useTranslations("Folder.statusBar.connection")
  return (
    <p className="text-2xs leading-snug text-amber-600 dark:text-amber-500">
      {t("reconnectInterrupts")}
    </p>
  )
}
