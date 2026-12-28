import z from "@codesmith/schemastery";
//#region lib/types/theme-settings.js
/** Theme preferences stored in the Host user-settings document. */
/** Built-in preferences accepted at the registry and settings boundaries. */
const THEME_PREFERENCES = [
	"light",
	"dark",
	"system",
	"catppuccin-mocha",
	"solarized-light",
	"ubuntu-dark"
];
/**
 * Base palette each built-in preference renders on; `system` follows the OS.
 * The Host boot script and the client registry both read the scheme from here,
 * never from the id.
 */
const THEME_COLOR_SCHEMES = {
	light: "light",
	dark: "dark",
	system: "system",
	"catppuccin-mocha": "dark",
	"solarized-light": "light",
	"ubuntu-dark": "dark"
};
/**
 * Token tables of the color themes built in beside light/dark (the boot script
 * reads only each palette's `--dsw-alias-bg-base`; the browser registry applies
 * the whole table). See theme-settings.ts for the mapping notes and known
 * limitations.
 */
const THEME_PALETTES = Object.freeze({
	/** Catppuccin Mocha: base, mantle and crust surfaces; pastel accents. */
	"catppuccin-mocha": Object.freeze({
		"--dsw-alias-bg-base": "#1e1e2e",
		"--dsw-alias-bg-layer-1": "#282839",
		"--dsw-alias-bg-layer-2": "#313244",
		"--dsw-alias-bg-layer-3": "#3b3c4f",
		"--dsw-alias-bg-overlay": "#45475a",
		"--dsw-alias-bg-module-platform": "#313244",
		"--dsw-alias-bg-multi-select": "#181825",
		"--dsw-alias-bg-skeleton": "rgba(205, 214, 244, 0.08)",
		"--dsw-alias-border-inverted": "rgba(205, 214, 244, 0.06)",
		"--dsw-alias-border-inverted2": "rgba(205, 214, 244, 0.08)",
		"--dsw-alias-border-l1": "rgba(205, 214, 244, 0.06)",
		"--dsw-alias-border-l2-darkmode-thin": "rgba(205, 214, 244, 0.06)",
		"--dsw-alias-border-l2": "rgba(205, 214, 244, 0.12)",
		"--dsw-alias-border-l3": "rgba(205, 214, 244, 0.16)",
		"--dsw-alias-border-l4": "rgba(205, 214, 244, 0.20)",
		"--dsw-alias-brand-primary": "#89b4fa",
		"--dsw-alias-brand-primary-new-colorprimary-new-color": "#89b4fa",
		"--dsw-alias-brand-text": "#cdd6f4",
		"--dsw-alias-button-contrast-fill": "#cdd6f4",
		"--dsw-alias-button-elevated-fill": "#313244",
		"--dsw-alias-button-floating-fill": "#181825",
		"--dsw-alias-button-floating-hover": "#313244",
		"--dsw-alias-button-ghost-active-border": "#585b70",
		"--dsw-alias-button-ghost-active-fill": "#313244",
		"--dsw-alias-button-ghost-active-hover": "#45475a",
		"--dsw-alias-button-info-fill": "#74c7ec",
		"--dsw-alias-button-info-hover": "#89dceb",
		"--dsw-alias-button-primary-dimmed": "#45475a",
		"--dsw-alias-button-primary-hover": "#9bbffb",
		"--dsw-alias-interactive-bg-active": "rgba(205, 214, 244, 0.14)",
		"--dsw-alias-interactive-bg-hover-accent": "rgba(205, 214, 244, 0.24)",
		"--dsw-alias-interactive-bg-hover-danger": "rgba(243, 139, 168, 0.15)",
		"--dsw-alias-interactive-bg-hover-solid": "#313244",
		"--dsw-alias-interactive-bg-hover": "rgba(205, 214, 244, 0.08)",
		"--dsw-alias-label-caption": "#7f849c",
		"--dsw-alias-label-deep-diving": "#b4befe",
		"--dsw-alias-label-deep-diving-shimmer": "rgba(180, 190, 254, 0.35)",
		"--dsw-alias-label-dimmed": "#585b70",
		"--dsw-alias-label-primary-bluish": "#89b4fa",
		"--dsw-alias-label-primary-dimmed": "#bac2de",
		"--dsw-alias-label-primary-foreground": "#1e1e2e",
		"--dsw-alias-label-primary-inverted": "#1e1e2e",
		"--dsw-alias-label-primary": "#cdd6f4",
		"--dsw-alias-label-secondary": "#a6adc8",
		"--dsw-alias-label-shimmer": "rgba(205, 214, 244, 0.3)",
		"--dsw-alias-label-tertiary": "#7f849c",
		"--dsw-alias-link": "#89b4fa",
		"--dsw-alias-markdown-citation": "#313244",
		"--dsw-alias-markdown-code-block-banner": "#11111b",
		"--dsw-alias-markdown-code-block": "#181825",
		"--dsw-alias-markdown-code-segment-selected": "#313244",
		"--dsw-alias-markdown-code-segment-unselected": "#181825",
		"--dsw-alias-markdown-inline-code": "#313244",
		"--dsw-alias-markdown-placeholder": "#313244",
		"--dsw-alias-markdown-tag": "#313244",
		"--dsw-alias-scrollbar-bg-l1": "#313244",
		"--dsw-alias-scrollbar-bg-l2": "#45475a",
		"--dsw-alias-scrollbar-hover-l1": "#45475a",
		"--dsw-alias-scrollbar-hover-l2": "#585b70",
		"--dsw-alias-state-business-primary": "#89b4fa",
		"--dsw-alias-state-business-tertiary": "rgba(137, 180, 250, 0.16)",
		"--dsw-alias-code-diff-added": "rgba(166, 227, 161, 0.12)",
		"--dsw-alias-code-diff-deleted": "rgba(243, 139, 168, 0.12)",
		"--dsw-alias-file-diff-added-bg": "rgb(38 48 44)",
		"--dsw-alias-file-diff-added-gutter": "rgb(30 38 36)",
		"--dsw-alias-file-diff-added-marker": "#a6e3a1",
		"--dsw-alias-file-diff-deleted-bg": "rgb(54 38 48)",
		"--dsw-alias-file-diff-deleted-gutter": "rgb(44 30 40)",
		"--dsw-alias-file-diff-deleted-marker": "#f38ba8",
		"--dsw-alias-state-done-primary": "#cba6f7",
		"--dsw-alias-state-error-primary": "#f38ba8",
		"--dsw-alias-state-error-secondary": "#f38ba8",
		"--dsw-alias-state-idle-primary": "#6c7086",
		"--dsw-alias-state-success-primary": "#a6e3a1",
		"--dsw-alias-state-success-secondary": "#a6e3a1",
		"--dsw-alias-state-success-tertiary": "rgba(166, 227, 161, 0.15)",
		"--dsw-alias-state-warn-label": "#f9e2af",
		"--dsw-alias-state-warn-primary": "#f9e2af",
		"--dsw-alias-state-warn-secondary": "#f9e2af",
		"--dsw-alias-state-warn-tertiary": "rgba(249, 226, 175, 0.15)",
		"--dsw-alias-switch-thumb": "#a6adc8",
		"--dsw-alias-toast-bg": "#45475a",
		"--dsw-alias-toast-label": "#cdd6f4",
		"--dsw-alias-tooltip-bg": "#45475a",
		"--dsw-menu-surface-fill": "rgba(49, 50, 68, 0.72)",
		"--dsw-alias-menu-group-header-fill": "rgba(49, 50, 68, 0.94)",
		"--dsw-specific-bubble-highlight": "#45475a",
		"--dsw-specific-bubble": "#313244",
		"--dsw-specific-input-major": "#181825",
		"--dsw-specific-login-input": "#11111b",
		"--dsw-specific-selector": "#313244",
		"--dsw-specific-sidebar-fill": "#181825",
		"--dsw-specific-sidebar-nav-item-active-accent": "#313244",
		"--dsw-specific-sidebar-nav-item-active": "#313244",
		"--dsw-specific-tip": "#313244",
		"--dsw-specific-menu": "rgba(49, 50, 68, 0.94)",
		"--dsw-alias-label-document-preview": "#a6adc8",
		"--shiki-token-constant": "#fab387",
		"--shiki-token-string": "#a6e3a1",
		"--shiki-token-comment": "#6c7086",
		"--shiki-token-keyword": "#cba6f7",
		"--shiki-token-parameter": "#eba0ac",
		"--shiki-token-function": "#89b4fa",
		"--shiki-token-string-expression": "#94e2d5",
		"--shiki-token-punctuation": "#9399b2",
		"--shiki-token-link": "#89b4fa",
	}),
	/** Solarized Light: base3 canvas and base2 panels; accent and markers deepened one step for AA. */
	"solarized-light": Object.freeze({
		"--dsw-alias-bg-base": "#fdf6e3",
		"--dsw-alias-bg-layer-1": "#fdf6e3",
		"--dsw-alias-bg-layer-2": "#fdf6e3",
		"--dsw-alias-bg-layer-3": "#fdf6e3",
		"--dsw-alias-bg-overlay": "#eee8d5",
		"--dsw-alias-bg-module-platform": "#eee8d5",
		"--dsw-alias-bg-multi-select": "#eee8d5",
		"--dsw-alias-bg-skeleton": "rgba(7, 54, 66, 0.05)",
		"--dsw-alias-border-l1": "rgba(7, 54, 66, 0.06)",
		"--dsw-alias-border-l2-darkmode-thin": "rgba(7, 54, 66, 0.10)",
		"--dsw-alias-border-l2": "rgba(7, 54, 66, 0.14)",
		"--dsw-alias-border-l3": "rgba(7, 54, 66, 0.18)",
		"--dsw-alias-border-l4": "rgba(7, 54, 66, 0.22)",
		"--dsw-alias-brand-primary": "#1e6fa8",
		"--dsw-alias-brand-primary-new-colorprimary-new-color": "#1e6fa8",
		"--dsw-alias-brand-text": "#073642",
		"--dsw-alias-button-contrast-fill": "#586e75",
		"--dsw-alias-button-elevated-fill": "#fdf6e3",
		"--dsw-alias-button-floating-fill": "#fdf6e3",
		"--dsw-alias-button-floating-hover": "#eee8d5",
		"--dsw-alias-button-ghost-active-border": "#93a1a1",
		"--dsw-alias-button-ghost-active-fill": "#e3ddc8",
		"--dsw-alias-button-ghost-active-hover": "#ddd6c1",
		"--dsw-alias-button-info-fill": "#1e6fa8",
		"--dsw-alias-button-info-hover": "#4085b5",
		"--dsw-alias-button-primary-dimmed": "#e3ddc8",
		"--dsw-alias-button-primary-hover": "#4085b5",
		"--dsw-alias-interactive-bg-active": "rgba(7, 54, 66, 0.10)",
		"--dsw-alias-interactive-bg-hover-accent": "rgba(30, 111, 168, 0.14)",
		"--dsw-alias-interactive-bg-hover-danger": "rgba(220, 50, 47, 0.08)",
		"--dsw-alias-interactive-bg-hover-solid": "#eee8d5",
		"--dsw-alias-interactive-bg-hover": "rgba(7, 54, 66, 0.06)",
		"--dsw-alias-label-caption": "#657b83",
		"--dsw-alias-label-deep-diving": "#1e6fa8",
		"--dsw-alias-label-deep-diving-shimmer": "rgba(30, 111, 168, 0.3)",
		"--dsw-alias-label-dimmed": "#93a1a1",
		"--dsw-alias-label-primary-bluish": "#1e6fa8",
		"--dsw-alias-label-primary-dimmed": "#073642",
		"--dsw-alias-label-primary-foreground": "#fdf6e3",
		"--dsw-alias-label-primary-inverted": "#fdf6e3",
		"--dsw-alias-label-primary": "#073642",
		"--dsw-alias-label-secondary": "#586e75",
		"--dsw-alias-label-shimmer": "rgba(7, 54, 66, 0.3)",
		"--dsw-alias-label-tertiary": "#657b83",
		"--dsw-alias-link": "#1e6fa8",
		"--dsw-alias-markdown-citation": "#e3ddc8",
		"--dsw-alias-markdown-code-block-banner": "#e8e2cf",
		"--dsw-alias-markdown-code-block": "#eee8d5",
		"--dsw-alias-markdown-code-segment-selected": "#fdf6e3",
		"--dsw-alias-markdown-code-segment-unselected": "#e8e2cf",
		"--dsw-alias-markdown-inline-code": "#eee8d5",
		"--dsw-alias-markdown-placeholder": "#eee8d5",
		"--dsw-alias-markdown-tag": "#e8e2cf",
		"--dsw-alias-scrollbar-bg-l1": "#ddd6c1",
		"--dsw-alias-scrollbar-bg-l2": "#ddd6c1",
		"--dsw-alias-scrollbar-hover-l1": "#c9c1a8",
		"--dsw-alias-scrollbar-hover-l2": "#c9c1a8",
		"--dsw-alias-state-business-primary": "#1e6fa8",
		"--dsw-alias-state-business-tertiary": "#dbe7ec",
		"--dsw-alias-code-diff-added": "rgba(133, 153, 0, 0.16)",
		"--dsw-alias-code-diff-deleted": "rgba(220, 50, 47, 0.12)",
		"--dsw-alias-file-diff-added-bg": "rgb(231 229 186)",
		"--dsw-alias-file-diff-added-gutter": "rgb(241 237 205)",
		"--dsw-alias-file-diff-added-marker": "#667600",
		"--dsw-alias-file-diff-deleted-bg": "rgb(249 222 205)",
		"--dsw-alias-file-diff-deleted-gutter": "rgb(251 234 218)",
		"--dsw-alias-file-diff-deleted-marker": "#c9302c",
		"--dsw-alias-state-done-primary": "#6c71c4",
		"--dsw-alias-state-error-primary": "#c9302c",
		"--dsw-alias-state-error-secondary": "#c9302c",
		"--dsw-alias-state-idle-primary": "#93a1a1",
		"--dsw-alias-state-success-primary": "#667600",
		"--dsw-alias-state-success-secondary": "#667600",
		"--dsw-alias-state-success-tertiary": "#e3e7cc",
		"--dsw-alias-state-warn-label": "#8a6800",
		"--dsw-alias-state-warn-primary": "#a07800",
		"--dsw-alias-state-warn-secondary": "#a07800",
		"--dsw-alias-state-warn-tertiary": "#efe6c4",
		"--dsw-alias-switch-thumb": "#fdf6e3",
		"--dsw-alias-toast-bg": "#073642",
		"--dsw-alias-toast-label": "#fdf6e3",
		"--dsw-alias-tooltip-bg": "#073642",
		"--dsw-menu-surface-fill": "rgba(253, 246, 227, 0.86)",
		"--dsw-alias-menu-group-header-fill": "rgba(238, 232, 213, 0.94)",
		"--dsw-specific-bubble-highlight": "#e3ddc8",
		"--dsw-specific-bubble": "#eee8d5",
		"--dsw-specific-input-major": "#fdf6e3",
		"--dsw-specific-login-input": "#eee8d5",
		"--dsw-specific-selector": "#eee8d5",
		"--dsw-specific-sidebar-fill": "#eee8d5",
		"--dsw-specific-sidebar-nav-item-active-accent": "#d8e6e3",
		"--dsw-specific-sidebar-nav-item-active": "#e3ddc8",
		"--dsw-specific-tip": "#eee8d5",
		"--dsw-specific-menu": "rgba(238, 232, 213, 0.94)",
		"--dsw-alias-label-document-preview": "#586e75",
		"--shiki-token-constant": "#d33682",
		"--shiki-token-string": "#2aa198",
		"--shiki-token-comment": "#93a1a1",
		"--shiki-token-keyword": "#859900",
		"--shiki-token-parameter": "#cb4b16",
		"--shiki-token-function": "#268bd2",
		"--shiki-token-string-expression": "#2aa198",
		"--shiki-token-punctuation": "#586e75",
		"--shiki-token-link": "#1e6fa8",
	}),
	/** Ubuntu Dark: the Yaru aubergine surface line under Ubuntu orange; accent text lightened for AA. */
	"ubuntu-dark": Object.freeze({
		"--dsw-alias-bg-base": "#421134",
		"--dsw-alias-bg-layer-1": "#4e1a40",
		"--dsw-alias-bg-layer-2": "#572149",
		"--dsw-alias-bg-layer-3": "#5e2750",
		"--dsw-alias-bg-overlay": "#77216f",
		"--dsw-alias-bg-module-platform": "#572149",
		"--dsw-alias-bg-multi-select": "#38092a",
		"--dsw-alias-bg-skeleton": "rgba(247, 247, 247, 0.08)",
		"--dsw-alias-border-inverted": "rgba(247, 247, 247, 0.06)",
		"--dsw-alias-border-inverted2": "rgba(247, 247, 247, 0.08)",
		"--dsw-alias-border-l1": "rgba(247, 247, 247, 0.06)",
		"--dsw-alias-border-l2-darkmode-thin": "rgba(247, 247, 247, 0.06)",
		"--dsw-alias-border-l2": "rgba(247, 247, 247, 0.12)",
		"--dsw-alias-border-l3": "rgba(247, 247, 247, 0.16)",
		"--dsw-alias-border-l4": "rgba(247, 247, 247, 0.20)",
		"--dsw-alias-brand-primary": "#e95420",
		"--dsw-alias-brand-primary-new-colorprimary-new-color": "#e95420",
		"--dsw-alias-brand-text": "#f7f7f7",
		"--dsw-alias-button-contrast-fill": "#f7f7f7",
		"--dsw-alias-button-elevated-fill": "#572149",
		"--dsw-alias-button-floating-fill": "#38092a",
		"--dsw-alias-button-floating-hover": "#572149",
		"--dsw-alias-button-ghost-active-border": "#873b80",
		"--dsw-alias-button-ghost-active-fill": "#572149",
		"--dsw-alias-button-ghost-active-hover": "#77216f",
		"--dsw-alias-button-info-fill": "#007aa6",
		"--dsw-alias-button-info-hover": "#0098cf",
		"--dsw-alias-button-primary-dimmed": "#77216f",
		"--dsw-alias-button-primary-hover": "#f08966",
		"--dsw-alias-interactive-bg-active": "rgba(247, 247, 247, 0.14)",
		"--dsw-alias-interactive-bg-hover-accent": "rgba(247, 247, 247, 0.24)",
		"--dsw-alias-interactive-bg-hover-danger": "rgba(239, 110, 125, 0.15)",
		"--dsw-alias-interactive-bg-hover-solid": "#572149",
		"--dsw-alias-interactive-bg-hover": "rgba(247, 247, 247, 0.08)",
		"--dsw-alias-label-caption": "#b181ac",
		"--dsw-alias-label-deep-diving": "#c6a7c4",
		"--dsw-alias-label-deep-diving-shimmer": "rgba(198, 167, 196, 0.35)",
		"--dsw-alias-label-dimmed": "#873b80",
		"--dsw-alias-label-primary-bluish": "#ee7f58",
		"--dsw-alias-label-primary-dimmed": "#d4bdd2",
		"--dsw-alias-label-primary-foreground": "#2c001e",
		"--dsw-alias-label-primary-inverted": "#2c001e",
		"--dsw-alias-label-primary": "#f7f7f7",
		"--dsw-alias-label-secondary": "#c7a7c4",
		"--dsw-alias-label-shimmer": "rgba(247, 247, 247, 0.3)",
		"--dsw-alias-label-tertiary": "#b181ac",
		"--dsw-alias-link": "#ee7f58",
		"--dsw-alias-markdown-citation": "#572149",
		"--dsw-alias-markdown-code-block-banner": "#2c001e",
		"--dsw-alias-markdown-code-block": "#38092a",
		"--dsw-alias-markdown-code-segment-selected": "#572149",
		"--dsw-alias-markdown-code-segment-unselected": "#38092a",
		"--dsw-alias-markdown-inline-code": "#572149",
		"--dsw-alias-markdown-placeholder": "#572149",
		"--dsw-alias-markdown-tag": "#572149",
		"--dsw-alias-scrollbar-bg-l1": "#572149",
		"--dsw-alias-scrollbar-bg-l2": "#77216f",
		"--dsw-alias-scrollbar-hover-l1": "#77216f",
		"--dsw-alias-scrollbar-hover-l2": "#873b80",
		"--dsw-alias-state-business-primary": "#ee7f58",
		"--dsw-alias-state-business-tertiary": "rgba(238, 127, 88, 0.16)",
		"--dsw-alias-code-diff-added": "rgba(20, 187, 45, 0.12)",
		"--dsw-alias-code-diff-deleted": "rgba(239, 110, 125, 0.12)",
		"--dsw-alias-file-diff-added-bg": "rgb(52 68 50)",
		"--dsw-alias-file-diff-added-gutter": "rgb(41 53 39)",
		"--dsw-alias-file-diff-added-marker": "#14bb2d",
		"--dsw-alias-file-diff-deleted-bg": "rgb(118 45 74)",
		"--dsw-alias-file-diff-deleted-gutter": "rgb(92 35 58)",
		"--dsw-alias-file-diff-deleted-marker": "#ef6e7d",
		"--dsw-alias-state-done-primary": "#ac7daa",
		"--dsw-alias-state-error-primary": "#ef6e7d",
		"--dsw-alias-state-error-secondary": "#ef6e7d",
		"--dsw-alias-state-idle-primary": "#836b80",
		"--dsw-alias-state-success-primary": "#14bb2d",
		"--dsw-alias-state-success-secondary": "#14bb2d",
		"--dsw-alias-state-success-tertiary": "rgba(20, 187, 45, 0.15)",
		"--dsw-alias-state-warn-label": "#f99b11",
		"--dsw-alias-state-warn-primary": "#f99b11",
		"--dsw-alias-state-warn-secondary": "#f99b11",
		"--dsw-alias-state-warn-tertiary": "rgba(249, 155, 17, 0.15)",
		"--dsw-alias-switch-thumb": "#c7a7c4",
		"--dsw-alias-toast-bg": "#77216f",
		"--dsw-alias-toast-label": "#f7f7f7",
		"--dsw-alias-tooltip-bg": "#77216f",
		"--dsw-menu-surface-fill": "rgba(87, 33, 73, 0.72)",
		"--dsw-alias-menu-group-header-fill": "rgba(87, 33, 73, 0.94)",
		"--dsw-specific-bubble-highlight": "#77216f",
		"--dsw-specific-bubble": "#572149",
		"--dsw-specific-input-major": "#38092a",
		"--dsw-specific-login-input": "#2c001e",
		"--dsw-specific-selector": "#572149",
		"--dsw-specific-sidebar-fill": "#38092a",
		"--dsw-specific-sidebar-nav-item-active-accent": "#572149",
		"--dsw-specific-sidebar-nav-item-active": "#572149",
		"--dsw-specific-tip": "#572149",
		"--dsw-specific-menu": "rgba(87, 33, 73, 0.94)",
		"--dsw-alias-label-document-preview": "#c7a7c4",
		"--shiki-token-constant": "#f99b11",
		"--shiki-token-string": "#14bb2d",
		"--shiki-token-comment": "#878787",
		"--shiki-token-keyword": "#ee7f58",
		"--shiki-token-parameter": "#b992b7",
		"--shiki-token-function": "#19b6ee",
		"--shiki-token-string-expression": "#48c5f2",
		"--shiki-token-punctuation": "#aea79f",
		"--shiki-token-link": "#ee7f58",
	})
});
/** Settings namespace owned by the theme plugin. */
const THEME_SETTINGS_NAMESPACE = "ui-theme";
/** Field carrying the selected built-in theme preference. */
const THEME_PREFERENCE_FIELD = "preference";
/** Field carrying the conversation content font size. */
const FONT_SIZE_FIELD = "fontSize";
/** Default preference when the user-settings document has no override. */
const DEFAULT_PREFERENCE = "system";
/** Smallest accepted content font size (px). */
const FONT_SIZE_MIN = 10;
/** Largest accepted content font size (px). */
const FONT_SIZE_MAX = 22;
/** Content font size when the user-settings document has no override (px). */
const DEFAULT_FONT_SIZE = 14;
/** Independently configurable font roles. */
const FONT_ROLES = [
	"text",
	"code",
	"terminal"
];
/**
* Font sizes by role. `text` is the conversation content size; `code` is the
* code-block size (inline code stays 1px larger); `terminal` is the sidebar
* terminal cell font size.
*/
const FONT_SIZE_SPECS = {
	text: {
		field: FONT_SIZE_FIELD,
		variable: "--cds-content-font-size",
		min: 10,
		max: 22,
		default: 14
	},
	code: {
		field: "codeFontSize",
		variable: "--cds-code-font-size",
		min: 10,
		max: 16,
		default: 11
	},
	terminal: {
		field: "terminalFontSize",
		variable: "--cds-terminal-font-size",
		min: 10,
		max: 20,
		default: 13
	}
};
/** Default font sizes by role. */
const DEFAULT_FONT_SIZES = Object.freeze({
	text: FONT_SIZE_SPECS.text.default,
	code: FONT_SIZE_SPECS.code.default,
	terminal: FONT_SIZE_SPECS.terminal.default
});
/** Settings field carrying each role's font-family list. */
const FONT_FAMILY_FIELDS = {
	text: "textFontFamily",
	code: "codeFontFamily",
	terminal: "terminalFontFamily"
};
/**
* Body variable carrying one role's normalized font list; the token sheet
* places it ahead of that role's built-in stack.
* @param kind - font role.
* @returns the CSS custom property name.
*/
function fontFamilyVariable(kind) {
	return `--cds-font-family-${kind}`;
}
/**
* Integer px schema for one role's font size.
* @param spec - the role's range and default.
* @returns the validated number schema.
*/
function fontSizeSchema(spec) {
	return z.number().step(1).min(spec.min).max(spec.max).default(spec.default);
}
z.object({
	[THEME_PREFERENCE_FIELD]: z.union([...THEME_PREFERENCES]).default(DEFAULT_PREFERENCE),
	[FONT_SIZE_FIELD]: fontSizeSchema(FONT_SIZE_SPECS.text),
	[FONT_SIZE_SPECS.code.field]: fontSizeSchema(FONT_SIZE_SPECS.code),
	[FONT_SIZE_SPECS.terminal.field]: fontSizeSchema(FONT_SIZE_SPECS.terminal),
	[FONT_FAMILY_FIELDS.text]: z.string().default(""),
	[FONT_FAMILY_FIELDS.code]: z.string().default(""),
	[FONT_FAMILY_FIELDS.terminal]: z.string().default("")
});
/** CSS Fonts generic and system family keywords, which must stay unquoted. */
const GENERIC_FAMILIES = new Set([
	"serif",
	"sans-serif",
	"monospace",
	"cursive",
	"fantasy",
	"system-ui",
	"ui-serif",
	"ui-sans-serif",
	"ui-monospace",
	"ui-rounded",
	"emoji",
	"math",
	"fangsong",
	"-apple-system",
	"blinkmacsystemfont"
]);
/**
* Normalize user input into a CSS font-family list. Names are comma separated;
* quotes, backslashes, angle brackets, and control characters are dropped, and
* every non-generic name is double-quoted, so the result is always a valid list
* safe to embed in inline CSS and boot scripts. Normalizing a result returns it unchanged.
* @param value - user-entered or stored font list.
* @returns the normalized list, or `''` when no family name remains.
*/
function normalizeFontFamily(value) {
	return value.split(",").map((name) => name.replace(/["'\\<>\u0000-\u001f\u007f]/gu, "").replace(/\s+/gu, " ").trim()).filter((name) => name !== "").map((name) => GENERIC_FAMILIES.has(name.toLowerCase()) ? name : `"${name}"`).join(", ");
}
//#endregion
//#region lib/types/boot-theme.js
/**
* Theme bootstrap row for the browser's pre-plugin interval. Each index
* render embeds the current durable built-in preference, font sizes, and
* font-family lists. Head CSS colors the document canvas before script
* execution; the body script installs the palette selector and font variables
* that the client presenters adopt.
*/
const LIGHT_BACKGROUND = "#fff";
const DARK_BACKGROUND = "#151517";
/** The palette's own canvas for a color theme; the base pair and `system` return undefined. */
function paletteBackground(preference) {
	return preference === "light" || preference === "dark" || preference === "system" ? void 0 : THEME_PALETTES[preference]["--dsw-alias-bg-base"];
}
/** CSS that colors the document canvas before any script executes. */
function bootThemeStyle(preference) {
	const canvas = (scheme) => {
		const background = paletteBackground(preference) ?? (scheme === "dark" ? DARK_BACKGROUND : LIGHT_BACKGROUND);
		return `:root{color-scheme:${scheme}}body{background-color:${background};--cds-boot-bg:${background}}`;
	};
	const scheme = THEME_COLOR_SCHEMES[preference];
	if (scheme === "system")
		return `${canvas("light")}@media(prefers-color-scheme:dark){${canvas("dark")}`;
	return canvas(scheme);
}
/** Build the body script that installs the palette selector and font variables. */
function bootThemeBodyScript(preference, fontSizes, fontFamilies) {
	const sizes = FONT_ROLES.map((role) => `\n  document.body.style.setProperty(${JSON.stringify(FONT_SIZE_SPECS[role].variable)}, ${JSON.stringify(`${fontSizes[role]}px`)})`).join("");
	const families = FONT_ROLES.flatMap((kind) => {
		const list = normalizeFontFamily(fontFamilies[kind]);
		return list === "" ? [] : [`\n  document.body.style.setProperty(${JSON.stringify(fontFamilyVariable(kind))}, ${JSON.stringify(list)})`];
	}).join("");
	return `(() => {
  const scheme = ${JSON.stringify(THEME_COLOR_SCHEMES[preference])}
  const systemDark = scheme === 'system'
    && typeof matchMedia !== 'undefined'
    && matchMedia('(prefers-color-scheme: dark)').matches
  const dark = scheme === 'dark' || systemDark
  document.documentElement.dataset.dsThemeSource = scheme
  document.body.toggleAttribute('data-ds-dark-theme', dark)${sizes}${families}
})()`;
}
/**
* Theme bootstrap rows: head CSS colors the document canvas before
* first paint, then the body script installs the palette selector and font
* size and font families before the shell mount and module script.
* @param preference - Current Host-backed built-in preference.
* @param fontSizes - Current Host-backed font sizes in px by role.
* @param fontFamilies - Current Host-backed font lists; each is normalized before embedding.
* @returns head and body script rows in execution order.
*/
function bootThemeInjections(preference = DEFAULT_PREFERENCE, fontSizes = DEFAULT_FONT_SIZES, fontFamilies = {
	text: "",
	code: "",
	terminal: ""
}) {
	return [{
		kind: "style",
		text: bootThemeStyle(preference)
	}, {
		kind: "script",
		placement: "body",
		text: bootThemeBodyScript(preference, fontSizes, fontFamilies)
	}];
}
//#endregion
//#region lib/types/index.js
/** Live theme and typography preferences. */
const Config = z.object({
	preference: z.union([...THEME_PREFERENCES]).default(DEFAULT_PREFERENCE).volatile(),
	fontSize: fontSizeSchema(FONT_SIZE_SPECS.text).volatile(),
	codeFontSize: fontSizeSchema(FONT_SIZE_SPECS.code).volatile(),
	terminalFontSize: fontSizeSchema(FONT_SIZE_SPECS.terminal).volatile(),
	textFontFamily: z.string().default("").volatile(),
	codeFontFamily: z.string().default("").volatile(),
	terminalFontFamily: z.string().default("").volatile()
});
/** Supply the current palette before browser plugins start.
* @param ctx Host plugin context.
* @param config Validated live theme preferences.
*/
function apply(ctx, config) {
	ctx.inject(["settings"], (child) => {
		child.effect(() => child.settings.configure({ auto: false }, ctx.fiber));
	});
	ctx.on("webserver/index-inject", (table) => {
		table.push(...bootThemeInjections(config.preference.get(), {
			text: config.fontSize.get(),
			code: config.codeFontSize.get(),
			terminal: config.terminalFontSize.get()
		}, {
			text: config.textFontFamily.get(),
			code: config.codeFontFamily.get(),
			terminal: config.terminalFontFamily.get()
		}));
	}, { prepend: true });
}
//#endregion
export { Config, DEFAULT_FONT_SIZE, DEFAULT_PREFERENCE, FONT_SIZE_FIELD, FONT_SIZE_MAX, FONT_SIZE_MIN, THEME_PREFERENCES, THEME_PREFERENCE_FIELD, THEME_SETTINGS_NAMESPACE, apply };
