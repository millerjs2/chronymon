"use strict";

// Light or dark: the reader's choice from the nav's toggle, kept in
// localStorage, or else the system's.  This script is in each page's
// head, so the theme is set before the page paints.  A chart takes its
// colors as it is drawn, so the toggle reloads the page to redraw them.
const THEME_KEY = "chronymon-theme";
const THEMES = ["light", "dark"];

const savedTheme = (() => {
  try {
    return localStorage.getItem(THEME_KEY);
  } catch {
    return null;
  }
})();
const systemTheme = window.matchMedia("(prefers-color-scheme: light)").matches ? "light" : "dark";
const currentTheme = THEMES.includes(savedTheme) ? savedTheme : systemTheme;
document.documentElement.dataset.theme = currentTheme;

// A color of the stylesheet's current theme, by its variable's name.
const cssColor = (name) => getComputedStyle(document.documentElement).getPropertyValue(name).trim();

document.addEventListener("DOMContentLoaded", () => {
  const nav = document.querySelector("nav.nav");
  if (!nav) return;
  const other = THEMES.find((theme) => theme !== currentTheme);
  const toggle = document.createElement("button");
  toggle.type = "button";
  toggle.id = "theme";
  toggle.textContent = other[0].toUpperCase() + other.slice(1);
  toggle.title = `Show the ${other} theme`;
  toggle.addEventListener("click", () => {
    try {
      localStorage.setItem(THEME_KEY, other);
    } catch {
      // Without storage the reload shows the system's theme again.
    }
    location.reload();
  });
  nav.append(toggle);
});
