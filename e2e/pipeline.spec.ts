import { test, expect, type Page } from '@playwright/test'

// The real app over a mocked backend: how the pipeline's state behaves around
// failures, late replies and mode changes, which no unit test can reach.

const RIG = {
  bones: ['root', 'spine'],
  parents: [null, 0],
  positions: [[0, 0, 0], [0, 0.5, 0]],
  rotations: [[0, 0, 0, 1], [0, 0, 0, 1]],
  scale: 1,
  pose: 'other'
}

async function open(page: Page, overrides: Record<string, unknown> = {}): Promise<void> {
  await page.route('**/model.glb', (r) =>
    r.fulfill({ path: 'assets/characters/fox.glb', contentType: 'model/gltf-binary' })
  )
  await page.addInitScript(
    ({ rig, overrides }) => {
      const w = window as unknown as Record<string, unknown>
      const bytes = async (): Promise<ArrayBuffer> => await (await fetch('/model.glb')).arrayBuffer()
      const replies: Record<string, unknown> = {
        build_info: { version: '0', target: 'e2e' },
        import_model: {
          name: 'fox.glb',
          path: '/fox.glb',
          import: { format: 'Glb', meshes: 1, bones: ['a', 'b'], skinned_meshes: 1, clips: ['Own"Clip'], motion_not_carried: 0, over_influence_limit: 0 }
        },
        skeleton_templates: [{ name: 'fox', bones: 2, chains: [], available: true, guidance: '' }],
        fit_skeleton: rig,
        skeleton_from_import: rig,
        bind_weights: { vertices: 1, weighted_bones: 1, excluded_bones: 0, fallback_vertices: 0, influence_histogram: [1, 0, 0, 0], unweighted_vertices: 0 },
        animation_clips: [{ name: 'Walk', duration: 1, tracks: 1 }, { name: 'Jump', duration: 1, tracks: 1 }],
        ...overrides
      }
      w.__TAURI_INTERNALS__ = {
        transformCallback: (cb: unknown) => cb,
        invoke: async (cmd: string) => {
          if (['load_model', 'animation_library', 'preview_animation'].includes(cmd)) return await bytes()
          const reply = replies[cmd] ?? null
          if (typeof reply !== 'object' || reply === null) return reply
          const { __fail, __delay, value } = reply as { __fail?: string; __delay?: number; value?: unknown }
          if (__delay !== undefined) await new Promise((done) => setTimeout(done, __delay))
          if (__fail !== undefined) throw new Error(__fail)
          return __delay === undefined ? reply : value
        }
      }
    },
    { rig: RIG, overrides }
  )
  await page.goto('/')
  await page.locator('#import').click()
  await expect(page.locator('#start-over')).toBeVisible()
}

const inspector = '.inspector h2'

test('a failed fit is reported and leaves the step usable', async ({ page }) => {
  await open(page, { fit_skeleton: { __fail: 'no limbs found' } })
  await page.locator('#rerig').click()
  await page.locator('[data-template="fox"]').click()
  await expect(page.getByRole('alert')).toHaveText('no limbs found')
  await expect(page.locator('[data-template="fox"]')).toBeEnabled()
})

test('a fit that finishes after Start over is dropped', async ({ page }) => {
  await open(page, { fit_skeleton: { __delay: 600, value: RIG } })
  await page.locator('#rerig').click()
  await page.locator('[data-template="fox"]').click()
  await page.locator('#start-over').click()
  await page.waitForTimeout(900)
  await expect(page.locator(inspector)).toHaveText('Import model')
  await expect(page.locator('[data-step="3"]')).toBeDisabled()
})

test('retargeting after playing own clips lists the library', async ({ page }) => {
  await open(page)
  await page.locator('#play-own').click()
  // The quote in the name survives the attribute it is stored in.
  await expect(page.locator('.clip-item')).toHaveAttribute('data-ownclip', 'Own"Clip')
  await page.locator('[data-step="0"]').click()
  await page.locator('#proceed-rigged').click()
  await expect(page.locator('[data-clip="Walk"]')).toBeVisible()
  await expect(page.locator('[data-ownclip]')).toHaveCount(0)
})

test('clearing the clip search brings clips back after a redraw', async ({ page }) => {
  await open(page)
  await page.locator('#proceed-rigged').click()
  await page.locator('#clip-search').fill('jump')
  await expect(page.locator('[data-clip="Walk"]')).toBeHidden()
  await page.locator('[data-view="both"]').click() // redraws the inspector
  await expect(page.locator('[data-view="both"]')).toBeFocused()
  await page.locator('#clip-search').fill('zzz')
  await expect(page.locator('#clip-none')).toBeVisible()
  await page.locator('#clip-search').fill('')
  await expect(page.locator('[data-clip="Walk"]')).toBeVisible()
})

test('a model still loading when the step changes appears anyway', async ({ page }) => {
  // Clicked the moment it exists, which is before the parse is done.
  await page.addInitScript(() => {
    const watch = new MutationObserver(() => {
      const button = document.querySelector<HTMLButtonElement>('#rerig')
      if (button === null) return
      watch.disconnect()
      button.click()
    })
    watch.observe(document, { childList: true, subtree: true })
  })
  await open(page)
  await expect(page.locator(inspector)).toHaveText('Choose skeleton')
  const canvas = page.locator('canvas').first()
  await page.waitForTimeout(1500)
  // The fox is lit and orange; the bare grid is grey on near-black.
  const png = (await canvas.screenshot()).toString('base64')
  const coloured = await page.evaluate(async (data) => {
    const image = new Image()
    image.src = `data:image/png;base64,${data}`
    await image.decode()
    const context = new OffscreenCanvas(image.width, image.height).getContext('2d')!
    context.drawImage(image, 0, 0)
    const pixels = context.getImageData(0, 0, image.width, image.height).data
    let count = 0
    for (let i = 0; i < pixels.length; i += 4) if (pixels[i]! - pixels[i + 2]! > 40) count++
    return count
  }, png)
  expect(coloured).toBeGreaterThan(1000)
})
