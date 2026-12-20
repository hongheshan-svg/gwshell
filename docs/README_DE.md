<div align="center">

# 🐚 GWShell

**Ein moderner plattformübergreifender SSH / Terminal-Manager**

[![Build & Release](https://github.com/hongheshan-svg/gwshell/actions/workflows/build.yml/badge.svg)](https://github.com/hongheshan-svg/gwshell/actions)
[![GitHub Release](https://img.shields.io/github/v/release/hongheshan-svg/gwshell?include_prereleases)](https://github.com/hongheshan-svg/gwshell/releases)
[![License](https://img.shields.io/github/license/hongheshan-svg/gwshell)](../LICENSE)

[English](../README.md) | [简体中文](README_ZH.md) | [日本語](README_JA.md) | [한국어](README_KO.md) | [Español](README_ES.md) | [Français](README_FR.md) | **Deutsch** | [Русский](README_RU.md)

</div>

---

## ✨ Funktionen

### Implementiert ✅

| Kategorie         | Funktion                        | Beschreibung                                                                                                     |
| ----------------- | ------------------------------- | ---------------------------------------------------------------------------------------------------------------- |
| **SSH**           | Multi-Tab SSH-Verbindungen      | Gleichzeitige Verbindung zu mehreren Servern                                                                     |
| **SSH**           | Passwort / Schlüssel / MFA-Auth | Passwort, privater Schlüssel, TOTP/2FA                                                                           |
| **SSH**           | Jump Host (-J)                  | Proxy-Verbindungen über Bastion                                                                                  |
| **SSH**           | SOCKS4/5, HTTP Proxies          | SSH-Verbindungen über Proxy-Server                                                                               |
| **SSH**           | Portweiterleitung               | Lokale Portweiterleitung (SSH-Tunnel)                                                                            |
| **SSH**           | Verbindungslatenz (Ping)        | Echtzeit-TCP-Latenzmessung                                                                                       |
| **SFTP**          | Dateibrowser                    | Remote-Dateisysteme durchsuchen                                                                                  |
| **SFTP**          | Upload / Download               | Dateiübertragung zwischen lokal und remote                                                                       |
| **SFTP**          | Inline-Texteditor               | Remote-Dateien direkt bearbeiten                                                                                 |
| **Terminal**      | Lokales Terminal                | PowerShell, CMD, Bash, Zsh usw.                                                                                  |
| **Terminal**      | Geteilter Bildschirm            | 1×1, 1×2, 2×2, 2×3, 2×4 Layouts                                                                                  |
| **Seriell**       | Serielle Portkonsole            | COM/ttyUSB Geräteverbindung                                                                                      |
| **Remotedesktop** | Computer steuern                | Einen anderen Computer mit GWShell sehen und steuern, mit Ton, Zwischenablage, Dateien und mehreren Bildschirmen |
| **Remotedesktop** | Steuerung erlauben              | Standardmäßig aus; dauerhaftes oder einmaliges Passwort; Windows, macOS und Linux (X11; Wayland experimentell)   |
| **Remotedesktop** | Unbeaufsichtigter Zugriff       | Optionaler Windows-Dienst, der auch den Anmeldebildschirm erreicht                                               |
| **AI**            | Anbieter-Verwaltung             | AI CLI-Anbieter konfigurieren und wechseln                                                                       |
| **UI**            | Dunkles / Helles Design         | Automatische Systemerkennung                                                                                     |
| **UI**            | i18n (English, 中文)            | Vollständig zweisprachig                                                                                         |
| **Daten**         | SQLite-Persistenz               | Lokale Speicherung aller Sitzungen und Einstellungen                                                             |
| **Update**        | Automatisches Update            | In-App Update-Prüfung und Installation                                                                           |

### Geplant 🚧

RDP-Verbindungen, Telnet, VNC-Viewer, Dateisynchronisation, Snippet-Manager, Sitzungsaufzeichnung, mehrsprachige i18n, Tab Drag & Drop, SSH config Import, Plugin-System

---

## 📦 Download

Laden Sie den Installer oder die portable Version für Ihre Plattform von [der neuesten Version](https://github.com/hongheshan-svg/gwshell/releases/latest) herunter.

---

## 🙏 Danksagungen

- [Tauri](https://tauri.app/), [xterm.js](https://xtermjs.org/), [Tabby](https://github.com/Eugeny/tabby), [WindTerm](https://github.com/nicedayzhu/WindTerm)

## 📄 Lizenz

[AGPL-3.0-only](../LICENSE) © GWShell Contributors
