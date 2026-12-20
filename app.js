(() => {
  'use strict';

  // Mobile navigation disclosure
  const navToggle = document.querySelector('.site-nav__toggle');
  const mobileNav = document.getElementById('mobile-nav');
  if (navToggle && mobileNav) {
    const closeMenu = (restoreFocus) => {
      mobileNav.hidden = true;
      navToggle.setAttribute('aria-expanded', 'false');
      navToggle.textContent = 'Menu';
      if (restoreFocus) navToggle.focus();
    };

    navToggle.addEventListener('click', () => {
      const open = navToggle.getAttribute('aria-expanded') === 'true';
      mobileNav.hidden = open;
      navToggle.setAttribute('aria-expanded', String(!open));
      navToggle.textContent = open ? 'Menu' : 'Close';
      if (!open) {
        const firstLink = mobileNav.querySelector('a');
        if (firstLink) firstLink.focus();
      }
    });

    mobileNav.addEventListener('click', (event) => {
      if (event.target.closest('a')) closeMenu(false);
    });

    document.addEventListener('keydown', (event) => {
      if (event.key === 'Escape' && navToggle.getAttribute('aria-expanded') === 'true') {
        closeMenu(true);
      }
    });
  }

  // Shared accessible roving-tabindex tablist controller
  const wireTablist = (tablist, onSelect) => {
    const tabs = Array.from(tablist.querySelectorAll('[role="tab"]'));
    if (!tabs.length) return;

    const activate = (tab, moveFocus) => {
      tabs.forEach((t) => {
        const selected = t === tab;
        t.setAttribute('aria-selected', String(selected));
        t.setAttribute('tabindex', selected ? '0' : '-1');
      });
      if (moveFocus) tab.focus();
      onSelect(tab);
    };

    tabs.forEach((tab, idx) => {
      tab.addEventListener('click', () => activate(tab, false));
      tab.addEventListener('keydown', (event) => {
        let next = null;
        if (event.key === 'ArrowRight') next = (idx + 1) % tabs.length;
        else if (event.key === 'ArrowLeft') next = (idx - 1 + tabs.length) % tabs.length;
        else if (event.key === 'Home') next = 0;
        else if (event.key === 'End') next = tabs.length - 1;
        if (next !== null) {
          event.preventDefault();
          activate(tabs[next], true);
        }
      });
    });
  };

  // Hero Wi-Fi stress test switcher (exact README.md Witcher 3 65 Mbps 20 s figures)
  const PROFILES = {
    step: {
      gapBefore: '595-1028 ms',
      gapNow: '44-45 ms',
      gapTone: 'improved',
      freezeBefore: '3-4',
      freezeNow: '0',
      freezeTone: 'improved',
      rateBefore: '15-18 Mbps',
      rateNow: '26-32 Mbps',
      rateTone: 'improved',
      note: 'Walking into a weaker Wi-Fi spot during The Witcher 3: near-1-second freezes drop to zero.'
    },
    lossy: {
      gapBefore: '48-57 ms',
      gapNow: '43-63 ms',
      gapTone: 'same',
      freezeBefore: '0-1',
      freezeNow: '0-3',
      freezeTone: 'same',
      rateBefore: '6-7 Mbps',
      rateNow: '64 Mbps',
      rateTone: 'improved',
      note: 'Spotty Wi-Fi with random hiccups: holds full video speed instead of crashing down to blurry quality.'
    },
    nextroom: {
      gapBefore: '82-133 ms',
      gapNow: '48-123 ms',
      gapTone: 'improved',
      freezeBefore: '3-4',
      freezeNow: '0-5',
      freezeTone: 'same',
      rateBefore: '25-26 Mbps',
      rateNow: '43-49 Mbps',
      rateTone: 'improved',
      note: 'One wall away from the router: sharper 1080p picture at nearly double the video speed.'
    },
    far: {
      gapBefore: '102-284 ms',
      gapNow: '71-139 ms',
      gapTone: 'improved',
      freezeBefore: '25-27',
      freezeNow: '25-30',
      freezeTone: 'same',
      rateBefore: '6 Mbps',
      rateNow: '13-15 Mbps',
      rateTone: 'improved',
      note: 'Far corner of the house: shorter pauses and double the speed, though router dropouts still show.'
    },
    near: {
      gapBefore: '21-28 ms',
      gapNow: '22-24 ms',
      gapTone: 'same',
      freezeBefore: '0',
      freezeNow: '0',
      freezeTone: 'same',
      rateBefore: '65 Mbps',
      rateNow: '66 Mbps',
      rateTone: 'same',
      note: 'Same room as the router: full video speed with zero freezes.'
    }
  };

  const setPairTone = (beforeValEl, afterValEl, tone) => {
    const improved = tone === 'improved';
    const beforeCell = beforeValEl.closest('.diff-cell');
    const afterCell = afterValEl.closest('.diff-cell');
    if (beforeCell) {
      beforeCell.classList.toggle('diff-cell--old', improved);
      beforeCell.classList.toggle('diff-cell--same', !improved);
    }
    if (afterCell) {
      afterCell.classList.toggle('diff-cell--new', improved);
      afterCell.classList.toggle('diff-cell--same', !improved);
    }
  };

  const profileList = document.querySelector('[aria-label="Wi-Fi test scenarios"]');
  const profilePanel = document.getElementById('profile-panel');
  if (profileList && profilePanel) {
    const field = (name) => document.querySelector(`[data-field="${name}"]`);
    wireTablist(profileList, (tab) => {
      const data = PROFILES[tab.dataset.profile];
      if (!data) return;
      profilePanel.setAttribute('aria-labelledby', tab.id);
      const gb = field('gap-before');
      const gn = field('gap-now');
      const fb = field('freeze-before');
      const fn = field('freeze-now');
      const rb = field('rate-before');
      const rn = field('rate-now');
      gb.textContent = data.gapBefore;
      gn.textContent = data.gapNow;
      setPairTone(gb, gn, data.gapTone);
      fb.textContent = data.freezeBefore;
      fn.textContent = data.freezeNow;
      setPairTone(fb, fn, data.freezeTone);
      rb.textContent = data.rateBefore;
      rn.textContent = data.rateNow;
      setPairTone(rb, rn, data.rateTone);
      field('profile-note').textContent = data.note;
    });
  }

  // Screens switcher
  const screenTabs = document.querySelector('[aria-label="StreamDeck screens"]');
  if (screenTabs) {
    const panels = Array.from(document.querySelectorAll('.screen-panel'));
    wireTablist(screenTabs, (tab) => {
      const targetId = tab.getAttribute('aria-controls');
      panels.forEach((panel) => {
        panel.hidden = panel.id !== targetId;
      });
    });
  }

  // Steam Deck overlay interactive preview controls
  const hudModeReadout = document.getElementById('hud-mode-readout');
  const hudCapReadout = document.getElementById('hud-cap-readout');
  const hudLive = document.getElementById('hud-live');

  document.querySelectorAll('[data-pacing]').forEach((btn) => {
    btn.addEventListener('click', () => {
      document.querySelectorAll('[data-pacing]').forEach((b) => {
        b.setAttribute('aria-pressed', String(b === btn));
      });
      const mode = btn.dataset.pacing;
      if (hudModeReadout) hudModeReadout.textContent = mode;
      if (hudLive) hudLive.textContent = `Smoothness mode set to ${mode}.`;
    });
  });

  document.querySelectorAll('[data-cap]').forEach((btn) => {
    btn.addEventListener('click', () => {
      document.querySelectorAll('[data-cap]').forEach((b) => {
        b.setAttribute('aria-pressed', String(b === btn));
      });
      const cap = btn.dataset.cap;
      if (hudCapReadout) hudCapReadout.textContent = cap;
      if (hudLive) hudLive.textContent = `Max stream speed set to ${cap}.`;
    });
  });

  // Copy build commands button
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
