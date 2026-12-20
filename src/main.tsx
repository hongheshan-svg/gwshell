import React from 'react';
import ReactDOM from 'react-dom/client';
import './i18n';
import type { ViewSetup } from './lib/remoteDesktop/windows';
import { isPhone } from './lib/remoteDesktop/mobile';

declare global {
  interface Window {
    /** Set by the backend in windows that are not the app itself. */
    __GWSHELL_VIEW__?: ViewSetup;
    __GWSHELL_NOTES__?: number;
  }
}

/** The app starts sessions and timers, so other windows must not load it. */
async function page(): Promise<React.ReactNode> {
  const { __GWSHELL_VIEW__: view, __GWSHELL_NOTES__: notes } = window;
  if (notes !== undefined) {
    const { NotesOverlay } = await import('./components/RemoteDesktop/NotesOverlay');
    return <NotesOverlay display={notes} />;
  }
  if (view) {
    document.documentElement.dataset.theme = view.theme;
    const { RemoteViewWindow } = await import('./components/RemoteDesktop/RemoteViewWindow');
    return <RemoteViewWindow setup={view} />;
  }
  // The phone only controls other computers: no terminals, so no App.
  if (isPhone(navigator.userAgent, window.location.search, import.meta.env.DEV)) {
    const { MobileApp } = await import('./components/Mobile/MobileApp');
    return <MobileApp />;
  }
  const { default: App } = await import('./App');
  return <App />;
}

const root = ReactDOM.createRoot(document.getElementById('root')!);
void page().then((content) => root.render(<React.StrictMode>{content}</React.StrictMode>));
