(() => {
  'use strict';

  // Light / Dark theme toggle
  const themeToggle = document.getElementById('theme-toggle');
  const root = document.documentElement;
  const mediaDark = window.matchMedia('(prefers-color-scheme: dark)');

  const getActiveTheme = () => {
    if (root.dataset.theme === 'dark' || root.dataset.theme === 'light') {
      return root.dataset.theme;
    }
    return mediaDark.matches ? 'dark' : 'light';
  };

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
      root.dataset.theme = next;
      try {
        localStorage.setItem('streamdeck-theme', next);
      } catch {}
      syncThemeLabel();
    });
    mediaDark.addEventListener('change', syncThemeLabel);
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

    document.addEventListener('keydown', (event) => {
      if (event.key === 'Escape' && menuToggle.getAttribute('aria-expanded') === 'true') {
        closeMenu(true);
      }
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
