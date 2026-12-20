import React, { useState } from 'react';
import { useTranslation } from 'react-i18next';
import type { TranslationKeys } from '../../i18n';
import { useSettingsStore } from '../../stores/settingsStore';
import { SIZES } from '../../lib/remoteDesktop/prefs';
import { readQuality, writeQuality } from '../../lib/remoteDesktop/mobile';

const QUALITY: Record<number, TranslationKeys | null> = {
  0: 'remote_quality_native',
  1920: 'remote_quality_balanced',
  1280: 'remote_quality_saver',
};
const QUALITY_NAMES: Record<number, string> = { 3840: '4K', 2560: '2K', 854: '480p' };

/** Language, theme and the picture quality that new sessions start with. */
export const MobileSettings: React.FC = () => {
  const { t } = useTranslation();
  const { theme, language } = useSettingsStore((s) => s.settings);
  const patch = useSettingsStore((s) => s.patch);
  const [quality, setQuality] = useState(readQuality);
  const lang = language === 'en' || language === 'English' ? 'en' : 'zh';

  return (
    <section className="mob-section">
      <h1>{t('remote_mobile_settings')}</h1>
      <label className="mob-field">
        <span>{t('remote_mobile_language')}</span>
        <select value={lang} onChange={(e) => void patch({ language: e.target.value })}>
          <option value="zh">简体中文</option>
          <option value="en">English</option>
        </select>
      </label>
      <label className="mob-field">
        <span>{t('remote_mobile_theme')}</span>
        <select
          value={theme}
          onChange={(e) => void patch({ theme: e.target.value === 'light' ? 'light' : 'dark' })}
        >
          <option value="dark">{t('remote_mobile_theme_dark')}</option>
          <option value="light">{t('remote_mobile_theme_light')}</option>
        </select>
      </label>
      <label className="mob-field">
        <span>{t('remote_quality')}</span>
        <select
          value={quality}
          onChange={(e) => {
            const edge = Number(e.target.value);
            setQuality(edge);
            writeQuality(edge);
          }}
        >
          {SIZES.map(({ maxEdge }) => {
            const key = QUALITY[maxEdge];
            return (
              <option key={maxEdge} value={maxEdge}>
                {key ? t(key) : QUALITY_NAMES[maxEdge]}
              </option>
            );
          })}
        </select>
      </label>
      <p className="mob-hint">{t('remote_mobile_quality_desc')}</p>
    </section>
  );
};
