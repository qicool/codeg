"use client"

import { useCallback } from "react"

// One observer/listener for all long-running status animations. Observe a
// stationary box: a shimmer's moving light starts outside its label.
const targets = new Map<
  Element,
  { visible: boolean; lights: Set<HTMLElement> }
>()
let observer: IntersectionObserver | undefined

function syncVisibility() {
  for (const { visible, lights } of targets.values()) {
    for (const light of lights) {
      light.toggleAttribute(
        "data-motion-paused",
        !visible || document.visibilityState === "hidden"
      )
    }
  }
}

/** Stop status motion outside the viewport or in a background window. */
export function observeAnimationVisibility(
  element: HTMLElement,
  target: Element = element
): () => void {
  if (!targets.size) {
    if (typeof IntersectionObserver === "function") {
      observer = new IntersectionObserver((entries) => {
        for (const entry of entries) {
          const state = targets.get(entry.target)
          if (state) state.visible = entry.isIntersecting
        }
        syncVisibility()
      })
    }
    document.addEventListener("visibilitychange", syncVisibility)
  }
  let state = targets.get(target)
  if (!state) {
    state = { visible: true, lights: new Set() }
    targets.set(target, state)
    observer?.observe(target)
  }
  state.lights.add(element)
  syncVisibility()
  return () => {
    state.lights.delete(element)
    element.removeAttribute("data-motion-paused")
    if (!state.lights.size) {
      observer?.unobserve(target)
      targets.delete(target)
    }
    if (!targets.size) {
      observer?.disconnect()
      observer = undefined
      document.removeEventListener("visibilitychange", syncVisibility)
    }
  }
}

/** React 19 callback ref: its cleanup also runs when a keyed light changes. */
export function useVisibleAnimationRef(watchParent = false) {
  return useCallback(
    (element: HTMLElement | null) => {
      if (element) {
        return observeAnimationVisibility(
          element,
          watchParent ? (element.parentElement ?? element) : element
        )
      }
    },
    [watchParent]
  )
}
