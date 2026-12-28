/**
 * Appearance preference row registered into the General section item slot
 * (figma 501:30012 'Frame 2117131228'): title + one preference cube per
 * built-in theme. Registered by this package — the theme feature owns its own
 * settings surface. Selection follows the persisted preference, never the
 * resolved active theme.
 */
import clsx from 'clsx'
import {
  IconDarkOutlineMedium, IconFollowsystemOutlineMedium, IconLightOutlineMedium,
} from '@codesmith/client-ui-primitives'
import type { PropsLocale, PropsRuntime, PropsStore } from '@codesmith/client-ui-slots'
import type { ThemePreference } from '../theme-settings.ts'
import type { ThemeKey } from './locales.ts'
import type {} from '@codesmith/client-ui-settings/client'
import type { createAppearanceRowStore } from './settings-store.ts'
import css from './AppearanceRow.module.css'

/** Injected business face: the preference write (t rides the standard locale seat). */
export interface AppearanceRowInjected {
  /** Switch the theme preference. */
  setTheme: (id: ThemePreference) => void
}

/** Full component props: runtime share + store share + locale seat + injected face. */
export type AppearanceRowComponentProps =
  PropsRuntime<'settings.general.item'> & PropsStore<ReturnType<typeof createAppearanceRowStore>>
  & PropsLocale<'settings.theme'> & AppearanceRowInjected

/** One cube: an outline icon (the base palettes and `system`) or an accent-over-base swatch (a color theme). */
type Cube = { id: ThemePreference; labelKey: ThemeKey } & (
  { Icon: typeof IconLightOutlineMedium } | { swatch: string })

/**
 * Cube order and marks (figma 501:30015-30017: Light, Dark, System). A color
 * theme's swatch is its palette's brand over base: THEME_PALETTES in
 * theme-settings.ts is the color authority, these gradients mirror it.
 */
const CUBES: readonly Cube[] = [
  { id: 'light', labelKey: 'appearance.light', Icon: IconLightOutlineMedium },
  { id: 'dark', labelKey: 'appearance.dark', Icon: IconDarkOutlineMedium },
  { id: 'system', labelKey: 'appearance.system', Icon: IconFollowsystemOutlineMedium },
  { id: 'catppuccin-mocha', labelKey: 'appearance.catppuccin-mocha', swatch: 'linear-gradient(135deg, #89b4fa 50%, #1e1e2e 50%)' },
  { id: 'solarized-light', labelKey: 'appearance.solarized-light', swatch: 'linear-gradient(135deg, #1e6fa8 50%, #fdf6e3 50%)' },
  { id: 'ubuntu-dark', labelKey: 'appearance.ubuntu-dark', swatch: 'linear-gradient(135deg, #e95420 50%, #421134 50%)' },
]

/**
 * Render the Appearance row.
 * @param props - composed slot props.
 * @returns the row element tree.
 */
export function AppearanceRow({ t, setTheme, useStore }: AppearanceRowComponentProps) {
  const preference = useStore(s => s.preference)
  return (
    <div className={css.group}>
      <div className={css.title}>{t('appearance.title')}</div>
      <div className={css.cubeRow}>
        {CUBES.map((cube) => (
          <button
            key={cube.id}
            type="button"
            className={clsx(css.themeCube, preference === cube.id && css.selected)}
            aria-pressed={preference === cube.id}
            onClick={() => { setTheme(cube.id) }}
          >
            {'swatch' in cube
              ? <span className={css.swatch} style={{ background: cube.swatch }} aria-hidden="true" />
              : <cube.Icon />}
            {t(cube.labelKey)}
          </button>
        ))}
      </div>
    </div>
  )
}
