// Shared zero-dependency accessibility primitives for the Suzaku Clipper popup.

/**
 * Binds WAI-ARIA Radio Group semantics (`role="radio"`, `aria-checked`, roving `tabindex`,
 * and Arrow/Home/End keyboard navigation with wrap-around) to a list of button elements.
 */
export function bindRadioGroup({ buttons, getValue, onSelect }) {
  const items = Array.from(buttons || []);
  const listeners = [];

  for (const btn of items) {
    btn.setAttribute("role", "radio");
  }

  function sync(selectedValue) {
    if (items.length === 0) return;
    let matchedIndex = -1;
    for (let i = 0; i < items.length; i += 1) {
      if (getValue(items[i]) === selectedValue) {
        matchedIndex = i;
        break;
      }
    }
    const focusableIndex = matchedIndex >= 0 ? matchedIndex : 0;
    for (let i = 0; i < items.length; i += 1) {
      const btn = items[i];
      const isChecked = i === matchedIndex;
      btn.classList.toggle("active", isChecked);
      btn.setAttribute("aria-checked", isChecked ? "true" : "false");
      btn.setAttribute("tabindex", i === focusableIndex ? "0" : "-1");
    }
  }

  function selectIndex(index, { moveFocus = false } = {}) {
    if (items.length === 0) return;
    const normalized = ((index % items.length) + items.length) % items.length;
    const target = items[normalized];
    const value = getValue(target);
    sync(value);
    if (moveFocus && typeof target.focus === "function") {
      target.focus();
    }
    if (typeof onSelect === "function") {
      onSelect(value, target);
    }
  }

  for (let i = 0; i < items.length; i += 1) {
    const btn = items[i];
    const handleClick = () => {
      selectIndex(i, { moveFocus: false });
    };
    const handleKeydown = (event) => {
      let nextIndex = null;
      if (event.key === "ArrowRight" || event.key === "ArrowDown") {
        nextIndex = i + 1;
      } else if (event.key === "ArrowLeft" || event.key === "ArrowUp") {
        nextIndex = i - 1;
      } else if (event.key === "Home") {
        nextIndex = 0;
      } else if (event.key === "End") {
        nextIndex = items.length - 1;
      }
      if (nextIndex === null) return;
      event.preventDefault();
      selectIndex(nextIndex, { moveFocus: true });
    };

    btn.addEventListener("click", handleClick);
    btn.addEventListener("keydown", handleKeydown);
    listeners.push({ btn, handleClick, handleKeydown });
  }

  function destroy() {
    for (const { btn, handleClick, handleKeydown } of listeners) {
      btn.removeEventListener("click", handleClick);
      btn.removeEventListener("keydown", handleKeydown);
    }
    listeners.length = 0;
  }

  return { sync, destroy };
}

/**
 * Binds `aria-pressed` state and `.active` styling to a group of toggle/filter chip buttons.
 */
export function bindToggleGroup({ buttons, getValue, onSelect }) {
  const items = Array.from(buttons || []);
  const listeners = [];

  function sync(activeValue) {
    for (const btn of items) {
      const isPressed = getValue(btn) === activeValue;
      btn.classList.toggle("active", isPressed);
      btn.setAttribute("aria-pressed", isPressed ? "true" : "false");
    }
  }

  for (const btn of items) {
    const handleClick = () => {
      const value = getValue(btn);
      sync(value);
      if (typeof onSelect === "function") {
        onSelect(value, btn);
      }
    };
    btn.addEventListener("click", handleClick);
    listeners.push({ btn, handleClick });
  }

  function destroy() {
    for (const { btn, handleClick } of listeners) {
      btn.removeEventListener("click", handleClick);
    }
    listeners.length = 0;
  }

  return { sync, destroy };
}

function isFocusableElement(el, container) {
  if (!el || typeof el.focus !== "function") return false;
  if (el.disabled || el.hidden) return false;
  if (el.isConnected === false) return false;
  if (container && typeof container.contains === "function" && !container.contains(el)) {
    return false;
  }
  return true;
}

/**
 * Coordinates view visibility (`hidden`) and keyboard focus across popup views so
 * switching views moves focus into the target view and returning to the default view
 * restores focus to the triggering opener control instead of dropping to `document.body`.
 */
export function createViewFocusManager({
  views,
  entryTargets = {},
  defaultView = "main",
  fallbackFocusTarget = null,
  doc = typeof document !== "undefined" ? document : null,
}) {
  let currentView = defaultView;
  let lastOpener = null;

  function showView(nextView, { opener = null } = {}) {
    const defaultContainer = views?.[defaultView] || null;
    if (currentView === defaultView && nextView !== defaultView) {
      let resolvedOpener = null;
      if (isFocusableElement(opener, defaultContainer)) {
        resolvedOpener = opener;
      } else if (
        doc?.activeElement &&
        doc.activeElement !== doc.body &&
        isFocusableElement(doc.activeElement, defaultContainer)
      ) {
        resolvedOpener = doc.activeElement;
      }
      lastOpener = resolvedOpener;
    }

    for (const [key, node] of Object.entries(views || {})) {
      if (node) {
        node.hidden = key !== nextView;
      }
    }

    const previousView = currentView;
    currentView = nextView;

    if (nextView !== defaultView) {
      const target = entryTargets[nextView];
      if (isFocusableElement(target, views?.[nextView])) {
        target.focus();
      }
      return;
    }

    if (previousView !== defaultView) {
      const openerToRestore = lastOpener;
      lastOpener = null;
      if (isFocusableElement(openerToRestore, defaultContainer)) {
        openerToRestore.focus();
      } else if (isFocusableElement(fallbackFocusTarget, defaultContainer)) {
        fallbackFocusTarget.focus();
      }
    }
  }

  function getCurrentView() {
    return currentView;
  }

  function getLastOpener() {
    return lastOpener;
  }

  return { showView, getCurrentView, getLastOpener };
}

/**
 * Updates `<html lang="...">` to match the resolved popup locale.
 */
export function syncDocumentLanguage(doc, lang) {
  if (doc?.documentElement && typeof lang === "string" && lang.trim()) {
    doc.documentElement.lang = lang.trim();
  }
}
