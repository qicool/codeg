import { act, cleanup, render } from "@testing-library/react"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

import { ShimmerLight } from "@/components/ui/shimmer-text"
import { useVisibleAnimationRef } from "./visible-animation"

let report: IntersectionObserverCallback
const observe = vi.fn()
const unobserve = vi.fn()
const disconnect = vi.fn()

beforeEach(() => {
  vi.stubGlobal(
    "IntersectionObserver",
    class {
      constructor(callback: IntersectionObserverCallback) {
        report = callback
      }
      observe = observe
      unobserve = unobserve
      disconnect = disconnect
    }
  )
})

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
  vi.clearAllMocks()
  delete (document as { visibilityState?: string }).visibilityState
})

function seen(target: Element, isIntersecting: boolean) {
  act(() => {
    report(
      [{ target, isIntersecting } as IntersectionObserverEntry],
      {} as IntersectionObserver
    )
  })
}

function windowShown(shown: boolean) {
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    value: shown ? "visible" : "hidden",
  })
  act(() => document.dispatchEvent(new Event("visibilitychange")))
}

function Spinner() {
  return <span data-testid="spinner" ref={useVisibleAnimationRef()} />
}

describe("visible status animations", () => {
  it("only resumes when both the window and the element are visible", () => {
    const { getByTestId } = render(<Spinner />)
    const spinner = getByTestId("spinner")
    seen(spinner, false)
    expect(spinner).toHaveAttribute("data-motion-paused")
    windowShown(false)
    seen(spinner, true)
    expect(spinner).toHaveAttribute("data-motion-paused")
    windowShown(true)
    expect(spinner).not.toHaveAttribute("data-motion-paused")
    seen(spinner, false)
    windowShown(false)
    windowShown(true)
    expect(spinner).toHaveAttribute("data-motion-paused")
  })

  it("watches the label rather than its moving light and cleans up on replacement", () => {
    const { container, rerender, unmount } = render(
      <span>
        <ShimmerLight text="Reading a.ts" />
      </span>
    )
    const label = container.firstElementChild!
    const oldLight = label.firstElementChild!
    expect(observe).toHaveBeenCalledWith(label)
    seen(label, false)
    expect(oldLight).toHaveAttribute("data-motion-paused")
    rerender(
      <span>
        <ShimmerLight text="Reading b.ts" />
      </span>
    )
    const light = label.firstElementChild!
    expect(oldLight).not.toHaveAttribute("data-motion-paused")
    seen(label, false)
    expect(light).toHaveAttribute("data-motion-paused")
    unmount()
    expect(light).not.toHaveAttribute("data-motion-paused")
    expect(unobserve).toHaveBeenCalledWith(label)
    expect(disconnect).toHaveBeenCalled()
  })

  it("still handles background windows without IntersectionObserver", () => {
    vi.stubGlobal("IntersectionObserver", undefined)
    windowShown(false)
    const { getByTestId } = render(<Spinner />)
    expect(getByTestId("spinner")).toHaveAttribute("data-motion-paused")
    windowShown(true)
    expect(getByTestId("spinner")).not.toHaveAttribute("data-motion-paused")
  })
})
