import type { BuiltinAgentType } from "@/lib/types"

export const PREWARM_AGENTS = [
  { type: "codex", label: "Codex" },
  { type: "open_code", label: "OpenCode" },
  { type: "code_buddy", label: "CodeBuddy" },
  { type: "deepseek", label: "DeepSeek Harness" },
  { type: "custom:atlas", label: "Atlas" },
] as const satisfies readonly {
  type: BuiltinAgentType | `custom:${string}`
  label: string
}[]
