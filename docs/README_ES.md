<div align="center">

# 🐚 GWShell

**Un moderno gestor de SSH / Terminal multiplataforma**

[![Build & Release](https://github.com/hongheshan-svg/gwshell/actions/workflows/build.yml/badge.svg)](https://github.com/hongheshan-svg/gwshell/actions)
[![GitHub Release](https://img.shields.io/github/v/release/hongheshan-svg/gwshell?include_prereleases)](https://github.com/hongheshan-svg/gwshell/releases)
[![License](https://img.shields.io/github/license/hongheshan-svg/gwshell)](../LICENSE)

[English](../README.md) | [简体中文](README_ZH.md) | [日本語](README_JA.md) | [한국어](README_KO.md) | **Español** | [Français](README_FR.md) | [Deutsch](README_DE.md) | [Русский](README_RU.md)

</div>

---

## ✨ Características

### Implementadas ✅

| Categoría             | Característica                         | Descripción                                                                                                         |
| --------------------- | -------------------------------------- | ------------------------------------------------------------------------------------------------------------------- |
| **SSH**               | Conexiones SSH multi-pestaña           | Conectar a múltiples servidores simultáneamente                                                                     |
| **SSH**               | Autenticación contraseña / clave / MFA | Contraseña, clave privada, TOTP/2FA                                                                                 |
| **SSH**               | Host de salto (-J)                     | Conexiones proxy a través de bastión                                                                                |
| **SSH**               | Proxies SOCKS4/5, HTTP                 | Enrutar conexiones SSH a través de proxies                                                                          |
| **SSH**               | Reenvío de puertos                     | Reenvío de puerto local (túnel SSH)                                                                                 |
| **SSH**               | Latencia de conexión (ping)            | Medición de latencia TCP en tiempo real                                                                             |
| **SFTP**              | Navegador de archivos                  | Navegar sistemas de archivos remotos                                                                                |
| **SFTP**              | Subir / Descargar                      | Transferir archivos entre local y remoto                                                                            |
| **SFTP**              | Editor de texto en línea               | Editar archivos remotos directamente                                                                                |
| **Terminal**          | Terminal local                         | PowerShell, CMD, Bash, Zsh, etc.                                                                                    |
| **Terminal**          | Pantalla dividida                      | Diseños 1×1, 1×2, 2×2, 2×3, 2×4                                                                                     |
| **Serial**            | Consola de puerto serie                | Conexión a dispositivos COM/ttyUSB                                                                                  |
| **Escritorio remoto** | Controlar un equipo                    | Ver y controlar otro equipo con GWShell, con sonido, portapapeles, archivos y varias pantallas                      |
| **Escritorio remoto** | Permitir el control                    | Desactivado por defecto; contraseña permanente o de un solo uso; Windows, macOS y Linux (X11; Wayland experimental) |
| **Escritorio remoto** | Acceso desatendido                     | Servicio opcional de Windows que también llega a la pantalla de inicio de sesión                                    |
| **AI**                | Gestión de proveedores                 | Configurar y cambiar proveedores de AI CLI                                                                          |
| **UI**                | Tema oscuro / claro                    | Detección automática del sistema                                                                                    |
| **UI**                | i18n (English, 中文)                   | Interfaz bilingüe completa                                                                                          |
| **Datos**             | Persistencia SQLite                    | Almacenamiento local de sesiones y configuraciones                                                                  |
| **Actualización**     | Actualización automática               | Verificación e instalación de actualizaciones en la app                                                             |

### Planificadas 🚧

Conexiones RDP, Telnet, visor VNC, sincronización de archivos, gestor de snippets, grabación de sesiones, i18n multi-idioma, arrastrar y soltar pestañas, importar SSH config, sistema de plugins

---

## 📦 Descargar

Descargue el instalador o la versión portátil para su plataforma desde [la última versión](https://github.com/hongheshan-svg/gwshell/releases/latest).

---

## 🙏 Agradecimientos

- [Tauri](https://tauri.app/), [xterm.js](https://xtermjs.org/), [Tabby](https://github.com/Eugeny/tabby), [WindTerm](https://github.com/nicedayzhu/WindTerm)

## 📄 Licencia

[AGPL-3.0-only](../LICENSE) © GWShell Contributors
