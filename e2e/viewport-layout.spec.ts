import { test, expect } from '@playwright/test'

// Integration + regression test for the viewport inside the REAL app shell —
// the layout the plain viewport-harness (trivial CSS) can't exercise.
//
// The bug this guards: `.viewport` (a grid item) defaulted to min-height:auto,
// so the canvas backing store inflated its grid cell, which grew the measured
// size, which grew the buffer next resize — a runaway (~5636px observed) that
// pushed the model off-screen while only the clear colour showed. The runaway
// is WKWebView-specific and does NOT reproduce in headless Chromium, so the
// behavioural checks below are integration coverage; the true regression guard
// is the `min-height: 0` CSS invariant, asserted directly and engine-agnostic.
test('the viewport canvas stays bounded to its cell and shows the model', async ({ page }) => {
  const logs: string[] = []
  page.on('console', (m) => logs.push(`[${m.type()}] ${m.text()}`))
  page.on('pageerror', (e) => logs.push(`[pageerror] ${e.message}`))

  await page.route('**/model.glb', (route) =>
    route.fulfill({ path: 'assets/models/model-human.glb', contentType: 'model/gltf-binary' })
  )

  const H = 800
  await page.setViewportSize({ width: 1200, height: H })
  await page.goto('/e2e/viewport-layout-harness.html')
  await page.waitForFunction(() => (window as unknown as Record<string, unknown>).__ready === true, {
    timeout: 30_000
  })

  const error = await page.evaluate(() => (window as unknown as Record<string, unknown>).__error)
  const m = (await page.evaluate(() => (window as unknown as Record<string, unknown>).__measure)) as {
    bufW: number
    bufH: number
    rectW: number
    rectH: number
  }
  const dpr = await page.evaluate(() => window.devicePixelRatio)
  console.log('LAYOUT measure:', JSON.stringify(m), 'dpr:', dpr, '| logs:', logs.join(' | '))

  expect(error).toBeUndefined()

  // Regression guard for the fix itself: since the runaway does not reproduce in
  // Chromium, assert the CSS invariant that prevents it. If someone drops
  // `min-height: 0` from `.viewport`, this fails in any engine.
  const minHeight = await page.evaluate(
    () => getComputedStyle(document.querySelector('.viewport')!).minHeight
  )
  expect(minHeight).toBe('0px')

  // Bounded: the canvas can never be taller than the window it lives in. Before
  // the min-height:0 fix, the backing store ran to several times this while the
  // model was pushed off-screen.
  expect(m.rectH).toBeLessThanOrEqual(H)
  expect(m.bufH).toBeLessThanOrEqual(Math.ceil(H * dpr) + 4)
  // ...and actually filling its cell, not collapsed to nothing.
  expect(m.rectH).toBeGreaterThan(200)

  // Stable: re-sample after more frames — a runaway would keep climbing.
  await page.waitForTimeout(600)
  const again = (await page.evaluate(() =>
    (window as unknown as { __sample: () => { bufH: number; rectH: number } }).__sample()
  )) as { bufH: number; rectH: number }
  console.log('LAYOUT resample:', JSON.stringify(again))
  expect(again.bufH).toBe(m.bufH)

  // Visible: screenshot the composited canvas (a real display grab, so it works
  // despite preserveDrawingBuffer:false). A blank uniform viewport compresses to
  // a tiny PNG; a lit, textured model is an order of magnitude larger.
  const shot = await page.locator('.viewport canvas').screenshot({ path: 'e2e/layout-shot.png' })
  console.log('LAYOUT screenshot bytes:', shot.length)
  expect(shot.length).toBeGreaterThan(12_000)
})

// Integration: the camera controls (preset views, zoom) actually change what is
// drawn. Driven through the public viewport API and verified by the composited
// image differing — no access to internal camera state.
test('preset views and zoom change the rendered image', async ({ page }) => {
  await page.route('**/model.glb', (route) =>
    route.fulfill({ path: 'assets/models/model-human.glb', contentType: 'model/gltf-binary' })
  )
  await page.setViewportSize({ width: 1200, height: 800 })
  await page.goto('/e2e/viewport-layout-harness.html')
  await page.waitForFunction(() => (window as unknown as Record<string, unknown>).__ready === true, {
    timeout: 30_000
  })
  const canvas = page.locator('.viewport canvas')

  const drive = async (fn: string, arg?: unknown): Promise<Buffer> => {
    await page.evaluate(
      ([f, a]) => {
        const vp = (window as unknown as { __viewport: Record<string, (x?: unknown) => void> })
          .__viewport
        vp[f as string](a)
      },
      [fn, arg] as const
    )
    await page.waitForTimeout(250)
    return await canvas.screenshot()
  }

  // A default (front-ish) framing, then straight down: a person seen from the
  // top is a very different image, so the bytes must differ.
  const front = await drive('reframe')
  const top = await drive('setView', 'top')
  expect(Buffer.compare(front, top)).not.toBe(0)

  // Zooming in from the front also changes the image.
  await drive('setView', 'front')
  const before = await canvas.screenshot()
  const zoomed = await drive('zoom', 0.5)
  expect(Buffer.compare(before, zoomed)).not.toBe(0)
})

// Blender-style navigation: the middle button (and Option+left on a
// middle-button-less Mac mouse) orbits; plain left is reserved for selection
// and must NOT orbit.
test('Blender navigation: middle-drag and Alt+left orbit, plain left does not', async ({ page }) => {
  await page.route('**/model.glb', (route) =>
    route.fulfill({ path: 'assets/models/model-human.glb', contentType: 'model/gltf-binary' })
  )
  await page.setViewportSize({ width: 1200, height: 800 })
  await page.goto('/e2e/viewport-layout-harness.html')
  await page.waitForFunction(() => (window as unknown as Record<string, unknown>).__ready === true, {
    timeout: 30_000
  })
  const canvas = page.locator('.viewport canvas')
  const box = await canvas.boundingBox()
  if (box === null) throw new Error('no canvas box')
  const cx = box.x + box.width / 2
  const cy = box.y + box.height / 2

  const reframe = async (): Promise<Buffer> => {
    await page.evaluate(() => (window as unknown as { __viewport: { reframe: () => void } }).__viewport.reframe())
    await page.waitForTimeout(400)
    return await canvas.screenshot()
  }
  const drag = async (button: 'left' | 'middle', alt: boolean): Promise<Buffer> => {
    if (alt) await page.keyboard.down('Alt')
    await page.mouse.move(cx, cy)
    await page.mouse.down({ button })
    await page.mouse.move(cx + 140, cy + 30, { steps: 8 })
    await page.mouse.up({ button })
    if (alt) await page.keyboard.up('Alt')
    await page.waitForTimeout(400)
    return await canvas.screenshot()
  }

  // Plain left drag: reserved for selection, must leave the camera untouched.
  const base1 = await reframe()
  expect(Buffer.compare(base1, await drag('left', false))).toBe(0)

  // Middle drag: orbits.
  const base2 = await reframe()
  expect(Buffer.compare(base2, await drag('middle', false))).not.toBe(0)

  // Option+left drag: emulates the middle button, orbits.
  const base3 = await reframe()
  expect(Buffer.compare(base3, await drag('left', true))).not.toBe(0)
})

// A wheel gesture (the trackpad two-finger swipe, or a mouse wheel) moves the
// camera. The handler intercepts every wheel itself so a trackpad swipe orbits
// Blender-style instead of zooming; either way the rendered image must change.
test('wheel gestures move the camera', async ({ page }) => {
  await page.route('**/model.glb', (route) =>
    route.fulfill({ path: 'assets/models/model-human.glb', contentType: 'model/gltf-binary' })
  )
  await page.setViewportSize({ width: 1200, height: 800 })
  await page.goto('/e2e/viewport-layout-harness.html')
  await page.waitForFunction(() => (window as unknown as Record<string, unknown>).__ready === true, {
    timeout: 30_000
  })
  const canvas = page.locator('.viewport canvas')
  const box = await canvas.boundingBox()
  if (box === null) throw new Error('no canvas box')
  await page.evaluate(() => (window as unknown as { __viewport: { reframe: () => void } }).__viewport.reframe())
  await page.waitForTimeout(400)
  const before = await canvas.screenshot()

  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2)
  await page.mouse.wheel(0, 80)
  await page.waitForTimeout(400)
  const after = await canvas.screenshot()
  expect(Buffer.compare(before, after)).not.toBe(0)
})

// The model transform tool draws a gizmo on the model and removes it again,
// without moving the camera.
test('the model transform gizmo appears and clears', async ({ page }) => {
  await page.route('**/model.glb', (route) =>
    route.fulfill({ path: 'assets/models/model-human.glb', contentType: 'model/gltf-binary' })
  )
  await page.setViewportSize({ width: 1200, height: 800 })
  await page.goto('/e2e/viewport-layout-harness.html')
  await page.waitForFunction(() => (window as unknown as Record<string, unknown>).__ready === true, {
    timeout: 30_000
  })
  const canvas = page.locator('.viewport canvas')
  const mode = (m: string): Promise<void> =>
    page.evaluate(
      (x) => (window as unknown as { __viewport: { setTransformMode: (m: string) => void } }).__viewport.setTransformMode(x),
      m
    )

  await page.evaluate(() => (window as unknown as { __viewport: { reframe: () => void } }).__viewport.reframe())
  await page.waitForTimeout(400)
  const base = await canvas.screenshot()

  await mode('rotate')
  await page.waitForTimeout(300)
  expect(Buffer.compare(base, await canvas.screenshot())).not.toBe(0) // gizmo drawn

  await mode('none')
  await page.waitForTimeout(300)
  expect(Buffer.compare(base, await canvas.screenshot())).toBe(0) // removed, camera unmoved
})

// Playback transport: a clip plays (time advances), pause freezes it, and seek
// jumps to a time. Drives the viewport's public playback API directly.
test('playback transport plays, pauses, and seeks', async ({ page }) => {
  await page.route('**/anim.glb', (route) =>
    route.fulfill({
      path: 'assets/animations/human-base-animations.glb',
      contentType: 'model/gltf-binary'
    })
  )
  await page.setViewportSize({ width: 1200, height: 800 })
  await page.goto('/e2e/viewport-layout-harness.html')
  await page.waitForFunction(() => (window as unknown as Record<string, unknown>).__ready === true, {
    timeout: 30_000
  })

  const time = (): Promise<number> =>
    page.evaluate(() => (window as unknown as { __viewport: { playbackTime: () => number } }).__viewport.playbackTime())

  const duration = (await page.evaluate(() =>
    (window as unknown as { __playFirstClip: (u: string) => Promise<number | null> }).__playFirstClip('/anim.glb')
  )) as number | null
  expect(duration).not.toBeNull()
  expect(duration as number).toBeGreaterThan(0)

  // Playing: time advances.
  await page.waitForTimeout(350)
  expect(await time()).toBeGreaterThan(0)

  // Paused: time holds.
  await page.evaluate(() => (window as unknown as { __viewport: { setPaused: (p: boolean) => void } }).__viewport.setPaused(true))
  const t2 = await time()
  await page.waitForTimeout(350)
  expect(Math.abs((await time()) - t2)).toBeLessThan(0.02)

  // Seek: jumps to the requested time.
  await page.evaluate(() => (window as unknown as { __viewport: { seek: (t: number) => void } }).__viewport.seek(0.5))
  expect(Math.abs((await time()) - 0.5)).toBeLessThan(0.01)
})

// `show` lifts a mesh so it stands on the grid; the solver works in the file's
// own coordinates. A click must report the latter, or the rig is fitted beside
// the mesh. The shark's lowest point is y = -0.72, so its middle is near y = 0.
test('a marker click reports mesh coordinates, not grid coordinates', async ({ page }) => {
  await page.route('**/model.glb', (route) =>
    route.fulfill({ path: 'assets/models/model-shark.glb', contentType: 'model/gltf-binary' })
  )
  await page.setViewportSize({ width: 1200, height: 800 })
  await page.goto('/e2e/viewport-layout-harness.html')
  await page.waitForFunction(() => (window as unknown as Record<string, unknown>).__ready === true, {
    timeout: 30_000
  })
  const bounds = await page.evaluate(async () => {
    const w = window as unknown as {
      __viewport: import('../app/src/viewport/scene').Viewport
      __picked: number[][]
    }
    const contents = await w.__viewport.show(await (await fetch('/model.glb')).arrayBuffer())
    w.__viewport.setView('right')
    w.__picked = []
    w.__viewport.beginMarkerPlacement({ onPlace: (p) => w.__picked.push(p), onMove: () => {} })
    return { min: contents.bounds.min.y, max: contents.bounds.max.y }
  })
  await page.waitForTimeout(300)
  const box = await page.locator('.viewport canvas').boundingBox()
  if (box === null) throw new Error('no canvas box')
  const at = [box.x + box.width / 2, box.y + box.height / 2] as const

  await page.keyboard.down('Alt') // Alt+left orbits; it must not drop a marker
  await page.mouse.click(...at)
  await page.keyboard.up('Alt')
  await page.mouse.click(...at)

  const picked = await page.evaluate(() => (window as unknown as { __picked: number[][] }).__picked)
  expect(picked).toHaveLength(1)
  const middle = (bounds.min + bounds.max) / 2
  expect(Math.abs((picked[0]?.[1] ?? NaN) - middle)).toBeLessThan((bounds.max - bounds.min) * 0.15)
})
