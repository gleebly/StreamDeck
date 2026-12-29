(() => {
  'use strict';

  // Dark (default) / Light theme toggle
  const themeToggle = document.getElementById('theme-toggle');
  const root = document.documentElement;

  const getActiveTheme = () => (root.dataset.theme === 'light' ? 'light' : 'dark');

  const syncThemeLabel = () => {
    if (!themeToggle) return;
    const next = getActiveTheme() === 'dark' ? 'light' : 'dark';
    const label = `Switch to ${next} mode`;
    themeToggle.setAttribute('aria-label', label);
    themeToggle.setAttribute('title', label);
  };

  if (themeToggle) {
    syncThemeLabel();
    themeToggle.addEventListener('click', () => {
      const next = getActiveTheme() === 'dark' ? 'light' : 'dark';
      root.classList.add('theme-switching');
      root.dataset.theme = next;
      requestAnimationFrame(() => root.classList.remove('theme-switching'));
      try {
        localStorage.setItem('streamdeck-theme', next);
      } catch {}
      syncThemeLabel();
    });
  }

  // Mobile navigation menu
  const menuToggle = document.querySelector('.menu-toggle');
  const mobileMenu = document.getElementById('mobile-menu');
  if (menuToggle && mobileMenu) {
    const closeMenu = (restoreFocus) => {
      mobileMenu.hidden = true;
      menuToggle.setAttribute('aria-expanded', 'false');
      menuToggle.textContent = 'Menu';
      if (restoreFocus) menuToggle.focus();
    };

    menuToggle.addEventListener('click', () => {
      const isOpen = menuToggle.getAttribute('aria-expanded') === 'true';
      mobileMenu.hidden = isOpen;
      menuToggle.setAttribute('aria-expanded', String(!isOpen));
      menuToggle.textContent = isOpen ? 'Menu' : 'Close';
      if (!isOpen) {
        const firstLink = mobileMenu.querySelector('a');
        if (firstLink) firstLink.focus();
      }
    });

    mobileMenu.addEventListener('click', (event) => {
      if (event.target.closest('a')) closeMenu(false);
    });

    document.addEventListener('click', (event) => {
      if (!mobileMenu.hidden && !mobileMenu.contains(event.target) && !menuToggle.contains(event.target)) closeMenu(false);
    });

    document.addEventListener('keydown', (event) => {
      if (event.key === 'Escape' && menuToggle.getAttribute('aria-expanded') === 'true') {
        closeMenu(true);
      }
    });
  }

  // Device tabs: automatic activation with roving focus.
  const tablist = document.querySelector('.device-tabs');
  if (tablist) {
    const tabs = [...tablist.querySelectorAll('[role="tab"]')];
    const activate = (tab, focus = false) => {
      tabs.forEach((item) => {
        const selected = item === tab;
        item.setAttribute('aria-selected', String(selected));
        item.tabIndex = selected ? 0 : -1;
        const panel = document.getElementById(item.getAttribute('aria-controls'));
        if (panel) panel.hidden = !selected;
      });
      if (focus) tab.focus();
    };
    tablist.addEventListener('click', (event) => {
      const tab = event.target.closest('[role="tab"]');
      if (tab && tablist.contains(tab)) activate(tab);
    });
    tablist.addEventListener('keydown', (event) => {
      const index = tabs.indexOf(document.activeElement);
      if (index < 0) return;
      let next;
      if (event.key === 'ArrowRight') next = (index + 1) % tabs.length;
      else if (event.key === 'ArrowLeft') next = (index - 1 + tabs.length) % tabs.length;
      else if (event.key === 'Home') next = 0;
      else if (event.key === 'End') next = tabs.length - 1;
      else return;
      event.preventDefault();
      activate(tabs[next], true);
    });
  }

  // Copy build commands
  const copyBtn = document.getElementById('copy-commands');
  const copyStatus = document.getElementById('copy-status');
  const buildCommands = document.getElementById('build-commands');
  if (copyBtn && copyStatus && buildCommands) {
    copyBtn.addEventListener('click', async () => {
      const text = buildCommands.textContent.trim();
      try {
        await navigator.clipboard.writeText(text);
        copyStatus.textContent = 'Commands copied to clipboard.';
      } catch {
        copyStatus.textContent = 'Unable to access clipboard. Select and copy the commands manually.';
      }
    });
  }
})();
