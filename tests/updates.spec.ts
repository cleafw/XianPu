import { expect, test } from '@playwright/test'

test('offers a startup update and lets the user retry with a domestic channel', async ({ page }) => {
  const mirror = 'https://updates.example.test/latest.json'
  const share = 'https://pan.quark.cn/s/example'
  const folder = 'C:\\Downloads\\Quark'
  const checks: { mirror?: string; quarkShare?: string; localFolder?: string }[] = []
  const opened: string[] = []
  await page.exposeFunction('updateTestInvoke', (command: string, args: { mirror?: string; quarkShare?: string; localFolder?: string; version?: string; url?: string }) => {
    switch (command) {
      case 'system_language': return 'zh'
      case 'existing_project_paths': return []
      case 'plugin:dialog|open': return folder
      case 'check_update':
        checks.push(args)
        return { release: { version: args.localFolder ? '0.5.2' : args.quarkShare ? '0.5.1' : '0.5.0',
          channel: args.localFolder ? 'local' : args.quarkShare ? 'quark' : 'github', notes: '测试更新' }, checked: true, errors: [] }
      case 'install_update':
        expect(args.version).toBe('0.5.1')
        throw new Error('Simulated download failure')
      case 'open_update_page': opened.push(args.url!); return
      default: return 1
    }
  })
  await page.addInitScript(() => {
    Object.assign(window, { isTauri: true, __TAURI_INTERNALS__: {
      metadata: { currentWindow: { label: 'main' } },
      transformCallback: () => 1,
      invoke: (window as unknown as { updateTestInvoke: unknown }).updateTestInvoke,
    } })
  })
  await page.goto('/')
  const dialog = page.getByRole('dialog', { name: '软件更新' })
  await expect(dialog.getByText('发现新版本 0.5.0')).toBeVisible()
  await dialog.getByRole('textbox', { name: '国内更新清单地址（HTTPS）' }).fill(mirror)
  await dialog.getByRole('textbox', { name: '夸克网盘分享链接' }).fill(share)
  await dialog.getByRole('button', { name: '检查更新' }).click()
  await expect(dialog.getByText('发现新版本 0.5.1')).toBeVisible()
  await expect(dialog.getByText('更新来源：夸克网盘')).toBeVisible()
  expect(checks).toEqual([{ mirror: '', quarkShare: '', localFolder: '' }, { mirror, quarkShare: share, localFolder: '' }])
  await dialog.getByRole('button', { name: '下载并安装更新' }).click()
  await expect(dialog.getByRole('alert')).toContainText('更新安装失败')
  await dialog.getByRole('button', { name: '打开下载页面' }).click()
  await expect.poll(() => opened).toEqual([share])
  await page.reload()
  await expect(dialog.getByText('发现新版本 0.5.1')).toBeVisible()
  await dialog.getByRole('button', { name: '选择更新文件夹' }).click()
  await expect(dialog.getByRole('textbox', { name: '本地更新文件夹' })).toHaveValue(folder)
  await dialog.getByRole('button', { name: '检查更新' }).click()
  await expect(dialog.getByText('发现新版本 0.5.2')).toBeVisible()
  await expect(dialog.getByRole('button', { name: '校验并安装更新' })).toBeVisible()
  await page.reload()
  await expect(dialog.getByText('发现新版本 0.5.2')).toBeVisible()
})
