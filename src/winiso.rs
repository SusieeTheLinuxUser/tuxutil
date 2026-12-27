//! Custom Windows 11 ISO (the MicroWin equivalent), rootless.
//! Port of `tuxutil/winiso.py`: 7z extracts the ISO, wimlib-imagex exports and
//! updates the install image, xorriso writes an El Torito ISO. No root, no mounts.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{json, Value};

use crate::cli::CliErr;
use crate::system::{self, Output};

const REQUIRED_TOOLS: &[&str] = &["7z", "wimlib-imagex", "xorriso"];

/// Stay under the 4 GiB ISO9660/Joliet file limit Windows Setup can read.
/// ponytail: xorriso here is not used to write UDF, so every file must fit.
pub const ISO_FILE_LIMIT: u64 = 4 * 1024 * 1024 * 1024 - 1024 * 1024;
const SPLIT_MIB: &str = "3800";

/// (package name, removed by default). Online removal only.
const BLOAT_APPS: &[(&str, bool)] = &[
    ("Microsoft.BingNews", true),
    ("Microsoft.BingWeather", true),
    ("Microsoft.GetHelp", true),
    ("Microsoft.Getstarted", true),
    ("Microsoft.MicrosoftOfficeHub", true),
    ("Microsoft.MicrosoftSolitaireCollection", true),
    ("Microsoft.MicrosoftStickyNotes", false),
    ("Microsoft.People", true),
    ("Microsoft.PowerAutomateDesktop", true),
    ("Microsoft.Todos", false),
    ("Microsoft.WindowsAlarms", false),
    ("Microsoft.WindowsCommunicationsApps", true),
    ("Microsoft.WindowsFeedbackHub", true),
    ("Microsoft.WindowsMaps", true),
    ("Microsoft.WindowsSoundRecorder", false),
    ("Microsoft.Xbox.TCUI", true),
    ("Microsoft.XboxGameOverlay", true),
    ("Microsoft.XboxGamingOverlay", true),
    ("Microsoft.XboxIdentityProvider", true),
    ("Microsoft.XboxSpeechToTextOverlay", true),
    ("Microsoft.XboxApp", true),
    ("Microsoft.GamingApp", true),
    ("Microsoft.YourPhone", true),
    ("Microsoft.ZuneMusic", true),
    ("Microsoft.ZuneVideo", true),
    ("Clipchamp.Clipchamp", true),
    ("Microsoft.549981C3F5F10", true), // Cortana
    ("Microsoft.Windows.DevHome", true),
    ("Microsoft.WindowsCamera", false),
    ("Microsoft.ScreenSketch", false),
    ("Microsoft.Windows.Photos", false),
    ("Microsoft.WindowsCalculator", false),
    ("Microsoft.WindowsStore", false),
    ("Microsoft.WindowsTerminal", false),
    ("Microsoft.WindowsNotepad", false),
    ("Microsoft.Paint", false),
    ("Microsoft.OutlookForWindows", true),
    ("Microsoft.Copilot", true),
    ("Microsoft.MicrosoftTeams", true),
    ("MicrosoftTeams", true),
    ("MSTeams", true),
];

const ONEDRIVE_SETUP: &[&str] = &[
    "/Windows/System32/OneDriveSetup.exe",
    "/Windows/SysWOW64/OneDriveSetup.exe",
];

/// Public setup-only keys (they select an edition; they do not activate Windows).
const PRODUCT_KEYS: &[(&str, &str)] = &[
    ("Core", "YTMG3-N6DKC-DKB77-7M9GH-8HVX7"),
    ("CoreN", "4CPRK-NM3K3-X6XXQ-RXX86-WXCHW"),
    ("CoreSingleLanguage", "BT79Q-G7N6G-PGBYW-4YWX6-6F4BT"),
    ("Professional", "VK7JG-NPHTM-C97JM-9MPGT-3V66T"),
    ("ProfessionalN", "2B87N-8KFHP-DKV6R-Y2C8J-PKCKT"),
    ("ProfessionalEducation", "8PTT6-RNW4C-6V7J2-C2D3X-MHBPB"),
    ("ProfessionalEducationN", "GJTYN-HDMQY-FRR76-HVGC7-QPF8P"),
    ("ProfessionalWorkstation", "DXG7C-N36C4-C4HTG-X4T3X-2YV77"),
    ("ProfessionalWorkstationN", "WYPNQ-8C467-V2W6J-TX4WX-WT2RQ"),
    ("Education", "YNMGQ-8RYV3-4PGQ3-C8XTP-7CFBY"),
    ("EducationN", "84NGF-MHBT6-FXBX8-QWJK7-DRR8H"),
    ("Enterprise", "NPPR9-FWDCX-D2C8J-H872K-2YT43"),
    ("EnterpriseN", "DPH2V-TTNVB-4X9Q3-TJR4H-KHJW4"),
];

/// ponytail: the WIM has a default language but no timezone. Map the language.
const LOCALE_DEFAULTS: &[(&str, &str, &str)] = &[
    ("en-US", "0409:00000409", "Pacific Standard Time"),
    ("en-GB", "0809:00000809", "GMT Standard Time"),
    ("de-DE", "0407:00000407", "W. Europe Standard Time"),
    ("fr-FR", "040c:0000040c", "Romance Standard Time"),
    ("es-ES", "0c0a:0000040a", "Romance Standard Time"),
    ("it-IT", "0410:00000410", "W. Europe Standard Time"),
    ("pt-BR", "0416:00000416", "E. South America Standard Time"),
    ("pt-PT", "0816:00000816", "GMT Standard Time"),
    ("nl-NL", "0413:00000413", "W. Europe Standard Time"),
    ("pl-PL", "0415:00000415", "Central European Standard Time"),
    ("ru-RU", "0419:00000419", "Russian Standard Time"),
    ("ja-JP", "0411:00000411", "Tokyo Standard Time"),
    ("ko-KR", "0412:00000412", "Korea Standard Time"),
    ("zh-CN", "0804:00000804", "China Standard Time"),
    ("zh-TW", "0404:00000404", "Taipei Standard Time"),
    ("sv-SE", "041d:0000041d", "W. Europe Standard Time"),
    ("da-DK", "0406:00000406", "Romance Standard Time"),
    ("fi-FI", "040b:0000040b", "FLE Standard Time"),
    ("nb-NO", "0414:00000414", "W. Europe Standard Time"),
    ("cs-CZ", "0405:00000405", "Central Europe Standard Time"),
    ("hu-HU", "040e:0000040e", "Central Europe Standard Time"),
    ("tr-TR", "041f:0000041f", "Turkey Standard Time"),
];

const REGISTRY_TWEAKS: &[(&str, &str, &str, &str)] = &[
    (
        r"HKLM\SOFTWARE\Policies\Microsoft\Windows\DataCollection",
        "AllowTelemetry",
        "REG_DWORD",
        "0",
    ),
    (
        r"HKLM\SOFTWARE\Policies\Microsoft\Windows\WindowsCopilot",
        "TurnOffWindowsCopilot",
        "REG_DWORD",
        "1",
    ),
    (
        r"HKLM\SOFTWARE\Policies\Microsoft\Windows\WindowsAI",
        "DisableAIDataAnalysis",
        "REG_DWORD",
        "1",
    ),
    (
        r"HKLM\SOFTWARE\Policies\Microsoft\Windows\WindowsAI",
        "AllowRecallEnablement",
        "REG_DWORD",
        "0",
    ),
    (
        r"HKLM\SOFTWARE\Policies\Microsoft\Windows\CloudContent",
        "DisableWindowsConsumerFeatures",
        "REG_DWORD",
        "1",
    ),
    (
        r"HKLM\SOFTWARE\Policies\Microsoft\Windows\CloudContent",
        "DisableSoftLanding",
        "REG_DWORD",
        "1",
    ),
    (
        r"HKLM\SOFTWARE\Policies\Microsoft\Windows\CloudContent",
        "DisableTailoredExperiencesWithDiagnosticData",
        "REG_DWORD",
        "1",
    ),
    (
        r"HKLM\SOFTWARE\Policies\Microsoft\Windows\System",
        "EnableActivityFeed",
        "REG_DWORD",
        "0",
    ),
    (
        r"HKLM\SOFTWARE\Policies\Microsoft\Windows\System",
        "PublishUserActivities",
        "REG_DWORD",
        "0",
    ),
    (
        r"HKLM\SOFTWARE\Policies\Microsoft\Windows\LocationAndSensors",
        "DisableLocation",
        "REG_DWORD",
        "1",
    ),
];

const USER_HIVE_TWEAKS: &[(&str, &str, &str)] = &[
    (
        r"Software\Microsoft\Windows\CurrentVersion\ContentDeliveryManager",
        "SilentInstalledAppsEnabled",
        "0",
    ),
    (
        r"Software\Microsoft\Windows\CurrentVersion\ContentDeliveryManager",
        "SystemPaneSuggestionsEnabled",
        "0",
    ),
    (
        r"Software\Microsoft\Windows\CurrentVersion\ContentDeliveryManager",
        "SubscribedContent-338388Enabled",
        "0",
    ),
    (
        r"Software\Microsoft\Windows\CurrentVersion\ContentDeliveryManager",
        "SubscribedContent-338389Enabled",
        "0",
    ),
    (
        r"Software\Microsoft\Windows\CurrentVersion\ContentDeliveryManager",
        "SubscribedContent-353694Enabled",
        "0",
    ),
    (
        r"Software\Microsoft\Windows\CurrentVersion\ContentDeliveryManager",
        "SubscribedContent-353696Enabled",
        "0",
    ),
    (
        r"Software\Microsoft\Windows\CurrentVersion\ContentDeliveryManager",
        "SubscribedContent-310093Enabled",
        "0",
    ),
    (
        r"Software\Policies\Microsoft\Windows\WindowsCopilot",
        "TurnOffWindowsCopilot",
        "1",
    ),
    (
        r"Software\Policies\Microsoft\Windows\WindowsAI",
        "DisableAIDataAnalysis",
        "1",
    ),
];

const WCM_NS: &str = "http://schemas.microsoft.com/WMIConfig/2002/State";
const UNATTEND_NS: &str = "urn:schemas-microsoft-com:unattend";

/// Erases disk 0 with no prompt, so it is opt-in. Booting this media on the wrong
/// PC would destroy data.
/// ponytail: GPT layout, UEFI boot only. Legacy BIOS installs use Setup's disk screen.
const WIPE_DISK0: &[&str] = &[
    "      <DiskConfiguration>",
    "        <Disk wcm:action=\"add\">",
    "          <DiskID>0</DiskID>",
    "          <WillWipeDisk>true</WillWipeDisk>",
    "          <CreatePartitions>",
    "            <CreatePartition wcm:action=\"add\">",
    "              <Order>1</Order>",
    "              <Type>EFI</Type>",
    "              <Size>260</Size>",
    "            </CreatePartition>",
    "            <CreatePartition wcm:action=\"add\">",
    "              <Order>2</Order>",
    "              <Type>MSR</Type>",
    "              <Size>128</Size>",
    "            </CreatePartition>",
    "            <CreatePartition wcm:action=\"add\">",
    "              <Order>3</Order>",
    "              <Type>Primary</Type>",
    "              <Extend>true</Extend>",
    "            </CreatePartition>",
    "          </CreatePartitions>",
    "          <ModifyPartitions>",
    "            <ModifyPartition wcm:action=\"add\">",
    "              <Order>1</Order>",
    "              <PartitionID>1</PartitionID>",
    "              <Format>FAT32</Format>",
    "              <Label>System</Label>",
    "            </ModifyPartition>",
    "            <ModifyPartition wcm:action=\"add\">",
    "              <Order>2</Order>",
    "              <PartitionID>2</PartitionID>",
    "            </ModifyPartition>",
    "            <ModifyPartition wcm:action=\"add\">",
    "              <Order>3</Order>",
    "              <PartitionID>3</PartitionID>",
    "              <Format>NTFS</Format>",
    "              <Label>Windows</Label>",
    "              <Letter>C</Letter>",
    "            </ModifyPartition>",
    "          </ModifyPartitions>",
    "        </Disk>",
    "        <WillShowUI>OnError</WillShowUI>",
    "      </DiskConfiguration>",
];

const INSTALL_TO: &[&str] = &[
    "          <InstallTo>",
    "            <DiskID>0</DiskID>",
    "            <PartitionID>3</PartitionID>",
    "          </InstallTo>",
    "          <InstallToAvailablePartition>false</InstallToAvailablePartition>",
];

const WIM_ENV: &[(&str, &str)] = &[("WIMLIB_IMAGEX_IGNORE_CASE", "1")];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edition {
    pub index: i64,
    pub name: String,
    pub arch: String,
    pub size_bytes: u64,
    pub build: String,
    pub edition_id: String,
    pub lang: String,
}

/// Build flags. `remove_apps` / `keep_apps` / `driver_dirs` are `None` when the
/// flag was not given (an explicit empty list is `Some([])`).
#[derive(Clone, PartialEq, Eq)]
pub struct BuildOptions {
    pub edition: String,
    pub remove_apps: Option<Vec<String>>,
    pub keep_apps: Option<Vec<String>>,
    pub remove_onedrive: bool,
    pub remove_edge: bool,
    pub apply_tweaks: bool,
    pub bypass_requirements: bool,
    pub local_username: String,
    pub local_password: String,
    pub locale: String,
    pub keyboard: String,
    pub timezone: String,
    pub driver_dirs: Option<Vec<String>>,
    pub disable_hibernation: bool,
    pub compact_os: bool,
    pub compression: String,
    pub wipe_disk: bool,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            edition: String::new(),
            remove_apps: None,
            keep_apps: None,
            remove_onedrive: true,
            remove_edge: false,
            apply_tweaks: true,
            bypass_requirements: true,
            local_username: String::new(),
            local_password: String::new(),
            locale: String::new(),
            keyboard: String::new(),
            timezone: String::new(),
            driver_dirs: None,
            disable_hibernation: true,
            compact_os: false,
            compression: "solid".into(),
            wipe_disk: false,
        }
    }
}

impl std::fmt::Debug for BuildOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The password is omitted on purpose (Python's field(repr=False)).
        f.debug_struct("BuildOptions")
            .field("edition", &self.edition)
            .field("remove_apps", &self.remove_apps)
            .field("keep_apps", &self.keep_apps)
            .field("remove_onedrive", &self.remove_onedrive)
            .field("remove_edge", &self.remove_edge)
            .field("apply_tweaks", &self.apply_tweaks)
            .field("bypass_requirements", &self.bypass_requirements)
            .field("local_username", &self.local_username)
            .field("locale", &self.locale)
            .field("keyboard", &self.keyboard)
            .field("timezone", &self.timezone)
            .field("driver_dirs", &self.driver_dirs)
            .field("disable_hibernation", &self.disable_hibernation)
            .field("compact_os", &self.compact_os)
            .field("compression", &self.compression)
            .field("wipe_disk", &self.wipe_disk)
            .finish()
    }
}

/// Clap-facing build arguments, one field per argparse flag.
pub struct BuildCli {
    pub iso: String,
    pub output: String,
    pub edition: String,
    pub remove_apps: Option<Vec<String>>,
    pub keep_apps: Option<Vec<String>>,
    pub no_remove_onedrive: bool,
    pub remove_edge: bool,
    pub no_tweaks: bool,
    pub no_bypass: bool,
    pub username: String,
    pub password: String,
    pub locale: String,
    pub keyboard: String,
    pub timezone: String,
    pub drivers: Option<Vec<String>>,
    pub no_disable_hibernation: bool,
    pub compact_os: bool,
    pub wipe_disk: bool,
    pub compression: String,
    pub work_dir: Option<String>,
}

fn die(message: impl Into<String>) -> CliErr {
    CliErr::Msg(message.into())
}

fn io_err(err: std::io::Error) -> CliErr {
    die(err.to_string())
}

/// Like io_err, but says which file or folder it was about.
fn path_err(path: &Path) -> impl Fn(std::io::Error) -> CliErr + '_ {
    move |err| die(format!("{}: {err}", path.display()))
}

/// Python's html.escape(quote=True).
fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

fn ps_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn joined(lines: &[String]) -> String {
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| (*s).to_string()).collect()
}

/// Failures become a one-line message (Python's SystemExit from `_run`) and
/// never include file contents. A missing binary stays a 127 for the CLI mapper.
fn win_run(
    cmd: &[String],
    check: bool,
    capture: bool,
    stdin_text: Option<&str>,
    extra_env: &[(&str, &str)],
) -> Result<Output, CliErr> {
    check_interrupt()?;
    let result = system::run_opts(cmd, check, capture, stdin_text, extra_env);
    check_interrupt()?;
    match result {
        Ok(out) => Ok(out),
        Err(system::RunError::NotFound(name)) => Err(CliErr::Run(system::RunError::NotFound(name))),
        Err(system::RunError::Failed { code, cmd }) => Err(die(format!(
            "Command failed ({code}): {}",
            system::shell_join(&cmd)
        ))),
    }
}

fn parse_wiminfo(text: &str) -> Result<Vec<Edition>, String> {
    let mut editions_raw: Vec<std::collections::HashMap<String, String>> = Vec::new();
    let mut current: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Index:") {
            if !current.is_empty() {
                editions_raw.push(std::mem::take(&mut current));
            }
            current.insert("Index".into(), rest.trim().to_string());
        } else if let Some((key, val)) = line.split_once(':') {
            if !current.is_empty() {
                current.insert(key.trim().to_string(), val.trim().to_string());
            }
        }
    }
    if !current.is_empty() {
        editions_raw.push(current);
    }
    let mut result = Vec::new();
    for edition in editions_raw {
        let idx: i64 = match edition.get("Index").map(String::as_str).unwrap_or("0") {
            "" => 0,
            text => text
                .parse()
                .map_err(|_| format!("invalid WIM index: {text}"))?,
        };
        if idx == 0 {
            continue;
        }
        let name = edition
            .get("Name")
            .cloned()
            .or_else(|| edition.get("Display Name").cloned())
            .unwrap_or_else(|| format!("Image {idx}"));
        let arch = edition
            .get("Architecture")
            .cloned()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".into());
        let total = match edition
            .get("Total Bytes")
            .map(String::as_str)
            .unwrap_or("0")
        {
            "" => 0,
            text => text
                .parse()
                .map_err(|_| format!("invalid WIM size: {text}"))?,
        };
        let build_num = edition
            .get("Build")
            .cloned()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "0".into());
        let sp_build = edition
            .get("Service Pack Build")
            .cloned()
            .unwrap_or_else(|| "0".into());
        let build_str = if sp_build.is_empty() || sp_build == "0" {
            build_num
        } else {
            format!("{build_num}.{sp_build}")
        };
        result.push(Edition {
            index: idx,
            name,
            arch,
            size_bytes: total,
            build: build_str,
            edition_id: edition.get("Edition ID").cloned().unwrap_or_default(),
            lang: edition.get("Default Language").cloned().unwrap_or_default(),
        });
    }
    Ok(result)
}

fn validate_iso(iso_path: &str) -> Result<(), CliErr> {
    if !Path::new(iso_path).is_file() {
        return Err(die(format!("ISO not found: {iso_path}")));
    }
    // query, not run: a read-only probe, so it still runs in --dry-run mode.
    let result = system::query(
        &argv(&[
            "7z",
            "l",
            iso_path,
            "sources/install.wim",
            "sources/install.esd",
        ]),
        std::time::Duration::from_secs(120),
    );
    if result.code != 0 {
        let detail = if result.stderr.trim().is_empty() {
            String::new()
        } else {
            format!("\n{}", result.stderr.trim())
        };
        return Err(die(format!("Cannot read ISO: {iso_path}{detail}")));
    }
    let listing = result.stdout.to_lowercase();
    if !listing.contains("install.wim") && !listing.contains("install.esd") {
        return Err(die(format!(
            "Not a Windows installation ISO (no sources/install.wim or install.esd): {iso_path}"
        )));
    }
    Ok(())
}

/// Unicode decimal-digit (category Nd) block starts. Each block is ten
/// consecutive codepoints, and Python's `int()` accepts them all (fullwidth
/// `６` parses as 6), so they are normalized before parsing a numeric index.
const ND_DIGIT_STARTS: &[u32] = &[
    0x30, 0x660, 0x6F0, 0x7C0, 0x966, 0x9E6, 0xA66, 0xAE6, 0xB66, 0xBE6, 0xC66, 0xCE6, 0xD66,
    0xDE6, 0xE50, 0xED0, 0xF20, 0x1040, 0x1090, 0x17E0, 0x1810, 0x1946, 0x19D0, 0x1A80, 0x1A90,
    0x1B50, 0x1BB0, 0x1C40, 0x1C50, 0xA620, 0xA8D0, 0xA900, 0xA9D0, 0xA9F0, 0xAA50, 0xABF0, 0xFF10,
    0x104A0, 0x10D30, 0x10D40, 0x11066, 0x110F0, 0x11136, 0x111D0, 0x112F0, 0x11450, 0x114D0,
    0x11650, 0x116C0, 0x116D0, 0x116DA, 0x11730, 0x118E0, 0x11950, 0x11BF0, 0x11C50, 0x11D50,
    0x11DA0, 0x11F50, 0x16130, 0x16A60, 0x16AC0, 0x16B50, 0x16D70, 0x1CCF0, 0x1D7CE, 0x1D7D8,
    0x1D7E2, 0x1D7EC, 0x1D7F6, 0x1E140, 0x1E2F0, 0x1E4F0, 0x1E5F1, 0x1E950, 0x1FBF0,
];

fn decimal_digit(c: char) -> Option<u32> {
    if let Some(d) = c.to_digit(10) {
        return Some(d);
    }
    let cp = c as u32;
    ND_DIGIT_STARTS
        .iter()
        .find(|&&start| cp >= start && cp < start + 10)
        .map(|&start| cp - start)
}

/// Like Python's `int(spec)` in base 10: `None` when Python would raise
/// ValueError, so the spec falls through to edition-name matching. Python
/// accepts any Unicode decimal digit and single underscores between digits.
fn parse_index(spec: &str) -> Option<i64> {
    let s = spec.trim();
    let (negative, body) = if let Some(rest) = s.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = s.strip_prefix('+') {
        (false, rest)
    } else {
        (false, s)
    };
    if body.is_empty() {
        return None;
    }
    let mut value: i128 = 0;
    let mut digits = 0u32;
    let mut after_underscore = true; // a leading or doubled underscore is invalid
    for c in body.chars() {
        if c == '_' {
            if after_underscore {
                return None;
            }
            after_underscore = true;
            continue;
        }
        let d = decimal_digit(c)?;
        after_underscore = false;
        digits += 1;
        // Python ints are unbounded; a huge index can never match an edition.
        value = value
            .checked_mul(10)
            .and_then(|v| v.checked_add(d as i128))
            .unwrap_or(i128::MAX);
    }
    if digits == 0 || after_underscore {
        return None;
    }
    let value = value.clamp(i64::MIN as i128, i64::MAX as i128) as i64;
    Some(if negative { -value } else { value })
}

fn available_editions(editions: &[Edition]) -> String {
    editions
        .iter()
        .map(|e| format!("{}: {}", e.index, e.name))
        .collect::<Vec<_>>()
        .join(", ")
}

fn resolve_edition(editions: &[Edition], spec: &str) -> Result<Edition, String> {
    if editions.is_empty() {
        return Err("No Windows editions found in the install image.".into());
    }
    if spec.is_empty() {
        for edition in editions {
            let folded = edition.name.to_lowercase();
            if folded.contains("pro")
                && !folded.contains("education")
                && !folded.contains(" n")
                && !folded.contains("workstation")
            {
                return Ok(edition.clone());
            }
        }
        return Ok(editions[0].clone());
    }
    if let Some(idx) = parse_index(spec) {
        return editions
            .iter()
            .find(|e| e.index == idx)
            .cloned()
            .ok_or_else(|| {
                format!(
                    "No edition with index {idx}. Available: {}",
                    available_editions(editions)
                )
            });
    }
    let spec_lower = spec.to_lowercase();
    if let Some(edition) = editions
        .iter()
        .find(|e| e.name.to_lowercase() == spec_lower)
    {
        return Ok(edition.clone());
    }
    // Whole words only, then the shortest name. "Pro" must not land on
    // "Pro for Workstations" just because that image is listed first, and "N"
    // must not match the "n" inside "Windows". Python's `(?<!\w)spec(?!\w)`.
    let mut matches: Vec<&Edition> = editions
        .iter()
        .filter(|e| contains_word(&e.name.to_lowercase(), &spec_lower))
        .collect();
    if matches.is_empty() {
        return Err(format!(
            "No edition matching '{spec}'. Available: {}",
            available_editions(editions)
        ));
    }
    matches.sort_by_key(|e| (e.name.len(), e.index));
    Ok(matches[0].clone())
}

fn py_repr(text: &str) -> String {
    let mut out = String::from("'");
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// XML 1.0 can only represent these characters; anything else would make the
/// answer file invalid, so the username is rejected before the build starts.
fn xml_char_ok(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r')
        || ('\u{20}'..='\u{D7FF}').contains(&c)
        || ('\u{E000}'..='\u{FFFD}').contains(&c)
        || (c as u32) >= 0x10000
}

fn validate_username(name: &str) -> Result<(), String> {
    let forbidden = "/\\[]:;|=,+*?<>\"@";
    if name.chars().count() > 20
        || name.trim().is_empty()
        || name != name.trim()
        || name.ends_with('.')
        || name
            .chars()
            .any(|c| forbidden.contains(c) || !xml_char_ok(c))
    {
        return Err(format!(
            "Invalid Windows username: {}. Use up to 20 characters without leading or trailing spaces, or / \\ [ ] : ; | = , + * ? < > \" @",
            py_repr(name)
        ));
    }
    let lower = name.to_lowercase();
    let device = (1..=9).any(|i| lower == format!("com{i}") || lower == format!("lpt{i}"));
    const RESERVED: &[&str] = &[
        "administrator",
        "guest",
        "defaultaccount",
        "system",
        "wdagutilityaccount",
        "con",
        "prn",
        "aux",
        "nul",
    ];
    if device || RESERVED.contains(&lower.as_str()) {
        return Err(format!(
            "{} is reserved by Windows. Pick another username.",
            py_repr(name)
        ));
    }
    Ok(())
}

/// An explicit removal list replaces the default one, and `keep_apps` wins over
/// both: the GUI always sends its (prefilled) removal list along with the keeps.
fn get_apps_to_remove(opts: &BuildOptions) -> Vec<String> {
    let remove = opts.remove_apps.clone().unwrap_or_else(|| {
        BLOAT_APPS
            .iter()
            .filter(|(_, default)| *default)
            .map(|(name, _)| (*name).to_string())
            .collect()
    });
    let keep: Vec<String> = opts
        .keep_apps
        .iter()
        .flatten()
        .map(|a| a.to_lowercase())
        .collect();
    remove
        .into_iter()
        .filter(|name| {
            let lower = name.to_lowercase();
            // The setup script matches '*name*' as a substring of the package
            // name, so a kept package whose name contains this entry would
            // still be removed by it (keeping Microsoft.MicrosoftTeams must
            // also drop the MicrosoftTeams entry).
            !keep.iter().any(|k| k.contains(&lower))
        })
        .collect()
}

fn check_disk_space(work_dir: &Path, iso_path: &Path) -> Result<(), CliErr> {
    let iso_size = std::fs::metadata(iso_path).map_err(io_err)?.len();
    let needed = iso_size.saturating_mul(3);
    let available = free_bytes(work_dir)?;
    if available < needed {
        let gb = 1024u64.pow(3);
        return Err(die(format!(
            "Not enough disk space. Need ~{} GB, have {} GB free in {}",
            needed / gb,
            available / gb,
            work_dir.display()
        )));
    }
    Ok(())
}

fn free_bytes(path: &Path) -> Result<u64, CliErr> {
    let text = path.to_str().ok_or_else(|| {
        die(format!(
            "work directory path is not valid UTF-8: {}",
            path.display()
        ))
    })?;
    let c = std::ffi::CString::new(text).map_err(|_| die("work directory path contains a NUL"))?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c.as_ptr(), &mut stat) };
    if rc != 0 {
        return Err(die(format!(
            "cannot check free space in {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        )));
    }
    Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

fn locale_defaults(locale: &str) -> (String, String) {
    let key = if locale.is_empty() { "en-US" } else { locale }.replace('_', "-");
    for (name, keyboard, timezone) in LOCALE_DEFAULTS {
        if name.eq_ignore_ascii_case(&key) {
            return ((*keyboard).to_string(), (*timezone).to_string());
        }
    }
    (key, "UTC".into())
}

fn arch_of(edition: &Edition) -> &'static str {
    match edition.arch.to_lowercase().as_str() {
        "x86_64" | "amd64" => "amd64",
        "x86" | "i386" => "x86",
        "arm64" | "aarch64" => "arm64",
        _ => "amd64",
    }
}

fn product_key(edition: &Edition) -> &'static str {
    PRODUCT_KEYS
        .iter()
        .find(|(id, _)| *id == edition.edition_id)
        .map(|(_, key)| *key)
        .unwrap_or("")
}

fn component_open(name: &str, arch: &str) -> String {
    format!(
        "    <component name=\"{name}\" processorArchitecture=\"{arch}\" publicKeyToken=\"31bf3856ad364e35\" language=\"neutral\" versionScope=\"nonSxS\" xmlns:wcm=\"{WCM_NS}\">"
    )
}

fn run_sync(order: i64, path: &str, description: &str) -> Vec<String> {
    vec![
        "        <RunSynchronousCommand wcm:action=\"add\">".into(),
        format!("          <Order>{order}</Order>"),
        format!("          <Path>{}</Path>", xml_escape(path)),
        format!(
            "          <Description>{}</Description>",
            xml_escape(description)
        ),
        "          <WillReboot>Never</WillReboot>".into(),
        "        </RunSynchronousCommand>".into(),
    ]
}

pub fn generate_autounattend(edition: &Edition, opts: &BuildOptions) -> String {
    let locale = if !opts.locale.is_empty() {
        opts.locale.clone()
    } else if !edition.lang.is_empty() {
        edition.lang.clone()
    } else {
        "en-US".into()
    };
    let (keyboard_default, timezone_default) = locale_defaults(&locale);
    let keyboard = if opts.keyboard.is_empty() {
        keyboard_default
    } else {
        opts.keyboard.clone()
    };
    let timezone = if opts.timezone.is_empty() {
        timezone_default
    } else {
        opts.timezone.clone()
    };
    let username = if opts.local_username.is_empty() {
        "User".to_string()
    } else {
        opts.local_username.clone()
    };
    let arch = arch_of(edition);
    let mut lines = vec![
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>".to_string(),
        format!("<unattend xmlns=\"{UNATTEND_NS}\" xmlns:wcm=\"{WCM_NS}\">"),
        "  <settings pass=\"windowsPE\">".into(),
        component_open("Microsoft-Windows-International-Core-WinPE", arch),
        "      <SetupUILanguage>".into(),
        format!("        <UILanguage>{}</UILanguage>", xml_escape(&locale)),
        "      </SetupUILanguage>".into(),
        format!("      <InputLocale>{}</InputLocale>", xml_escape(&keyboard)),
        format!("      <SystemLocale>{}</SystemLocale>", xml_escape(&locale)),
        format!("      <UILanguage>{}</UILanguage>", xml_escape(&locale)),
        format!("      <UserLocale>{}</UserLocale>", xml_escape(&locale)),
        "    </component>".into(),
        component_open("Microsoft-Windows-Setup", arch),
    ];
    if opts.wipe_disk {
        lines.extend(WIPE_DISK0.iter().map(|s| (*s).to_string()));
    }
    lines.extend([
        "      <ImageInstall>".into(),
        "        <OSImage>".into(),
        "          <InstallFrom>".into(),
        "            <MetaData wcm:action=\"add\">".into(),
        "              <Key>/IMAGE/NAME</Key>".into(),
        format!("              <Value>{}</Value>", xml_escape(&edition.name)),
        "            </MetaData>".into(),
        "          </InstallFrom>".into(),
    ]);
    lines.extend(INSTALL_TO.iter().map(|s| (*s).to_string()));
    lines.extend([
        "          <WillShowUI>OnError</WillShowUI>".into(),
        "        </OSImage>".into(),
        "      </ImageInstall>".into(),
        "      <UserData>".into(),
    ]);
    if !opts.wipe_disk {
        lines.retain(|line| !INSTALL_TO.contains(&line.as_str()));
    }
    let key = product_key(edition);
    if !key.is_empty() {
        lines.extend([
            "        <ProductKey>".into(),
            format!("          <Key>{key}</Key>"),
            "          <WillShowUI>OnError</WillShowUI>".into(),
            "        </ProductKey>".into(),
        ]);
    }
    lines.extend([
        "        <AcceptEula>true</AcceptEula>".into(),
        "      </UserData>".into(),
    ]);
    if opts.bypass_requirements {
        lines.push("      <RunSynchronous>".into());
        for (offset, (value, desc)) in [
            ("BypassTPMCheck", "Bypass TPM check"),
            ("BypassSecureBootCheck", "Bypass Secure Boot check"),
            ("BypassRAMCheck", "Bypass RAM check"),
            ("BypassCPUCheck", "Bypass CPU check"),
            ("BypassStorageCheck", "Bypass storage check"),
        ]
        .into_iter()
        .enumerate()
        {
            let cmd = format!(
                "reg add \"HKLM\\SYSTEM\\Setup\\LabConfig\" /v {value} /t REG_DWORD /d 1 /f"
            );
            lines.extend(run_sync((offset as i64) + 1, &cmd, desc));
        }
        lines.push("      </RunSynchronous>".into());
    }
    lines.extend([
        "      <DynamicUpdate>".into(),
        "        <Enable>false</Enable>".into(),
        "        <WillShowUI>Never</WillShowUI>".into(),
        "      </DynamicUpdate>".into(),
        "    </component>".into(),
        "  </settings>".into(),
        "  <settings pass=\"specialize\">".into(),
        component_open("Microsoft-Windows-International-Core", arch),
        format!("      <InputLocale>{}</InputLocale>", xml_escape(&keyboard)),
        format!("      <SystemLocale>{}</SystemLocale>", xml_escape(&locale)),
        format!("      <UILanguage>{}</UILanguage>", xml_escape(&locale)),
        format!("      <UserLocale>{}</UserLocale>", xml_escape(&locale)),
        "    </component>".into(),
        component_open("Microsoft-Windows-Shell-Setup", arch),
        "      <ComputerName>*</ComputerName>".into(),
        format!("      <TimeZone>{}</TimeZone>", xml_escape(&timezone)),
        "    </component>".into(),
        component_open("Microsoft-Windows-Deployment", arch),
        "      <RunSynchronous>".into(),
    ]);
    let mut spec = 0i64;
    for (cmd, desc) in [
        (
            "reg add \"HKLM\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\OOBE\" /v BypassNRO /t REG_DWORD /d 1 /f",
            "Allow offline local account",
        ),
        (
            "reg add \"HKLM\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\OOBE\" /v DisablePrivacyExperience /t REG_DWORD /d 1 /f",
            "Skip privacy experience",
        ),
    ] {
        spec += 1;
        lines.extend(run_sync(spec, cmd, desc));
    }
    if opts.apply_tweaks {
        for (key_path, vname, vtype, data) in REGISTRY_TWEAKS {
            spec += 1;
            let cmd = format!("reg add \"{key_path}\" /v {vname} /t {vtype} /d {data} /f");
            lines.extend(run_sync(spec, &cmd, vname));
        }
    }
    if opts.disable_hibernation {
        spec += 1;
        lines.extend(run_sync(spec, "powercfg /h off", "Disable hibernation"));
    }
    if opts.compact_os {
        spec += 1;
        lines.extend(run_sync(
            spec,
            "compact /compactos:always",
            "Compact the OS",
        ));
    }
    spec += 1;
    lines.extend(run_sync(
        spec,
        "powershell.exe -NoProfile -ExecutionPolicy Bypass -File C:\\Windows\\Setup\\Scripts\\tuxutil-setup.ps1 -Phase Specialize",
        "TuxUtil specialize setup",
    ));
    lines.extend([
        "      </RunSynchronous>".into(),
        "    </component>".into(),
        "  </settings>".into(),
        "  <settings pass=\"oobeSystem\">".into(),
        component_open("Microsoft-Windows-Shell-Setup", arch),
        "      <OOBE>".into(),
        "        <HideEULAPage>true</HideEULAPage>".into(),
        "        <HideLocalAccountScreen>true</HideLocalAccountScreen>".into(),
        "        <HideOEMRegistrationScreen>true</HideOEMRegistrationScreen>".into(),
        "        <HideOnlineAccountScreens>true</HideOnlineAccountScreens>".into(),
        "        <HideWirelessSetupInOOBE>true</HideWirelessSetupInOOBE>".into(),
        "        <NetworkLocation>Home</NetworkLocation>".into(),
        "        <ProtectYourPC>3</ProtectYourPC>".into(),
        "        <SkipMachineOOBE>true</SkipMachineOOBE>".into(),
        "        <SkipUserOOBE>true</SkipUserOOBE>".into(),
        "      </OOBE>".into(),
        "      <UserAccounts>".into(),
        "        <LocalAccounts>".into(),
        "          <LocalAccount wcm:action=\"add\">".into(),
        format!("            <Name>{}</Name>", xml_escape(&username)),
        format!(
            "            <DisplayName>{}</DisplayName>",
            xml_escape(&username)
        ),
        "            <Group>Administrators</Group>".into(),
        "            <Password>".into(),
        format!(
            "              <Value>{}</Value>",
            xml_escape(&opts.local_password)
        ),
        "              <PlainText>true</PlainText>".into(),
        "            </Password>".into(),
        "          </LocalAccount>".into(),
        "        </LocalAccounts>".into(),
        "      </UserAccounts>".into(),
        "      <AutoLogon>".into(),
        "        <Enabled>true</Enabled>".into(),
        format!("        <Username>{}</Username>", xml_escape(&username)),
        "        <LogonCount>1</LogonCount>".into(),
        "        <Password>".into(),
        format!(
            "          <Value>{}</Value>",
            xml_escape(&opts.local_password)
        ),
        "          <PlainText>true</PlainText>".into(),
        "        </Password>".into(),
        "      </AutoLogon>".into(),
        "      <FirstLogonCommands>".into(),
        "        <SynchronousCommand wcm:action=\"add\">".into(),
        "          <Order>1</Order>".into(),
        "          <CommandLine>powershell.exe -NoProfile -ExecutionPolicy Bypass -File C:\\Windows\\Setup\\Scripts\\tuxutil-setup.ps1 -Phase FirstLogon</CommandLine>".into(),
        "          <Description>TuxUtil post-install setup</Description>".into(),
        "          <RequiresUserInput>false</RequiresUserInput>".into(),
        "        </SynchronousCommand>".into(),
        "      </FirstLogonCommands>".into(),
        "    </component>".into(),
        "  </settings>".into(),
        "</unattend>".into(),
    ]);
    joined(&lines)
}

pub fn generate_setup_script(
    apps_to_remove: &[String],
    remove_onedrive: bool,
    remove_edge: bool,
    apply_tweaks: bool,
    install_drivers: bool,
) -> String {
    let mut lines = vec![
        "param([string]$Phase = 'FirstLogon')".to_string(),
        "$ErrorActionPreference = 'Continue'".into(),
        "$log = New-Object System.Collections.Generic.List[string]".into(),
        "function Log([string]$m) { $script:log.Add($m) }".into(),
        "Log 'TuxUtil Post-Install Report'".into(),
        "Log '=========================='".into(),
        "Log ('Date: ' + (Get-Date -Format o))".into(),
        "Log ('PHASE_BEGIN ' + $Phase)".into(),
        "Log ('USER ' + [Environment]::UserName)".into(),
        "Log ('WHOAMI ' + (& whoami 2>&1 | Out-String).Trim())".into(),
        String::new(),
        "$appsToRemove = @(".into(),
    ];
    for app in apps_to_remove {
        lines.push(format!("    {}", ps_quote(app)));
    }
    lines.extend([
        ")".into(),
        String::new(),
        "Log 'App Removal Results:'".into(),
        "foreach ($appPattern in $appsToRemove) {".into(),
        "    $packages = @(Get-AppxProvisionedPackage -Online | Where-Object {".into(),
        "        $_.PackageName -like ('*' + $appPattern + '*') -or $_.DisplayName -like ('*' + $appPattern + '*') })".into(),
        "    if (-not $packages) { Log ('  ABSENT: ' + $appPattern); continue }".into(),
        "    foreach ($pkg in $packages) {".into(),
        "        try {".into(),
        "            Remove-AppxProvisionedPackage -Online -PackageName $pkg.PackageName -ErrorAction Stop".into(),
        "            Log ('  REMOVED: ' + $pkg.PackageName)".into(),
        "        } catch {".into(),
        "            Log ('  FAILED: ' + $pkg.PackageName + ' - ' + $_.Exception.Message)".into(),
        "        }".into(),
        "    }".into(),
        "    Get-AppxPackage -AllUsers -Name ('*' + $appPattern + '*') | Remove-AppxPackage -AllUsers -ErrorAction SilentlyContinue".into(),
        "}".into(),
        String::new(),
    ]);
    if remove_onedrive {
        lines.extend([
            "Log 'OneDrive Removal:'".into(),
            "$onedrive = \"$env:SystemRoot\\System32\\OneDriveSetup.exe\"".into(),
            "$onedrive32 = \"$env:SystemRoot\\SysWOW64\\OneDriveSetup.exe\"".into(),
            "if (Test-Path $onedrive) {".into(),
            "    Start-Process $onedrive -ArgumentList '/uninstall' -Wait -ErrorAction SilentlyContinue".into(),
            "    Log '  OneDrive uninstalled (64-bit)'".into(),
            "} elseif (Test-Path $onedrive32) {".into(),
            "    Start-Process $onedrive32 -ArgumentList '/uninstall' -Wait -ErrorAction SilentlyContinue".into(),
            "    Log '  OneDrive uninstalled (32-bit)'".into(),
            "} else {".into(),
            "    Log '  OneDrive setup not found (already removed from image)'".into(),
            "}".into(),
            "Log ('ONEDRIVE_SETUP ' + (Test-Path $onedrive))".into(),
            String::new(),
        ]);
    }
    if remove_edge {
        lines.extend([
            "Log 'Edge Removal:'".into(),
            "$edgeDir = \"${env:ProgramFiles(x86)}\\Microsoft\\Edge\\Application\"".into(),
            "if (Test-Path $edgeDir) {".into(),
            "    $edgeVer = Get-ChildItem $edgeDir -Directory | Where-Object { $_.Name -match '^\\d' } | Select-Object -First 1".into(),
            "    if ($edgeVer) {".into(),
            "        $installer = Join-Path $edgeVer.FullName 'Installer\\setup.exe'".into(),
            "        if (Test-Path $installer) {".into(),
            "            Start-Process $installer -ArgumentList '--uninstall','--system-level','--force-uninstall' -Wait -ErrorAction SilentlyContinue".into(),
            "            Log '  Edge uninstall attempted'".into(),
            "        }".into(),
            "    }".into(),
            "} else {".into(),
            "    Log '  Edge not found'".into(),
            "}".into(),
            String::new(),
        ]);
    }
    if apply_tweaks {
        lines.extend([
            "if ($Phase -eq 'Specialize') {".into(),
            "    $hive = Join-Path $env:SystemDrive 'Users\\Default\\NTUSER.DAT'".into(),
            "    if (Test-Path $hive) {".into(),
            "        & reg.exe load 'HKU\\TuxDefault' $hive | Out-Null".into(),
        ]);
        if remove_onedrive {
            lines.push(
                "        & reg.exe delete 'HKU\\TuxDefault\\Software\\Microsoft\\Windows\\CurrentVersion\\Run' /v OneDriveSetup /f 2>$null | Out-Null".into(),
            );
        }
        for (subkey, name, data) in USER_HIVE_TWEAKS {
            lines.push(format!(
                "        & reg.exe add {} /v {} /t REG_DWORD /d {data} /f | Out-Null",
                ps_quote(&format!("HKU\\TuxDefault\\{subkey}")),
                ps_quote(name)
            ));
        }
        lines.extend([
            "        & reg.exe unload 'HKU\\TuxDefault' | Out-Null".into(),
            "        Log 'reg.exe load default user hive: done'".into(),
            "    } else {".into(),
            "        Log 'reg.exe load default user hive: NTUSER.DAT missing'".into(),
            "    }".into(),
            "}".into(),
            String::new(),
        ]);
    }
    if install_drivers {
        lines.extend([
            "if (Test-Path 'C:\\Drivers') {".into(),
            "    Get-ChildItem -Path 'C:\\Drivers' -Recurse -Filter *.inf -ErrorAction SilentlyContinue | ForEach-Object {".into(),
            "        Log ('PNPUTIL ' + $_.FullName)".into(),
            "        $out = & pnputil.exe /add-driver $_.FullName /install 2>&1 | Out-String".into(),
            "        Log $out.Trim()".into(),
            "    }".into(),
            "}".into(),
            String::new(),
        ]);
    }
    lines.extend([
        "Log ''".into(),
        "Log 'Remaining Provisioned Apps:'".into(),
        "$remaining = @(Get-AppxProvisionedPackage -Online | Select-Object -ExpandProperty DisplayName | Sort-Object)".into(),
        "foreach ($app in $remaining) { Log ('  REMAINING: ' + $app) }".into(),
        "Log ('REMAINING_COUNT ' + $remaining.Count)".into(),
        "if (Test-Path 'C:\\Drivers') {".into(),
        "    Get-ChildItem 'C:\\Drivers' -Recurse -File -ErrorAction SilentlyContinue | ForEach-Object { Log ('DRIVER_FILE ' + $_.FullName) }".into(),
        "} else { Log 'DRIVER_FILE none' }".into(),
        "Log ('PHASE_END ' + $Phase)".into(),
        "$log -join \"`r`n\" | Out-File -FilePath (Join-Path $env:SystemRoot 'Setup\\Scripts\\tuxutil-log.txt') -Encoding UTF8 -Append".into(),
        "if ($Phase -eq 'FirstLogon') {".into(),
        "    Remove-Item -Force -ErrorAction SilentlyContinue \"$env:SystemRoot\\Panther\\unattend*.xml\", \"$env:SystemRoot\\Panther\\Unattend\\*.xml\"".into(),
        "}".into(),
        "exit 0".into(),
    ]);
    joined(&lines)
}

fn wim_export_argv(
    src: &str,
    index: i64,
    dest: &str,
    compression: &str,
) -> Result<Vec<String>, String> {
    if !matches!(compression, "solid" | "lzx" | "none") {
        return Err(format!("Unknown compression: {compression}"));
    }
    let mut cmd = vec![
        "wimlib-imagex".to_string(),
        "export".into(),
        src.into(),
        index.to_string(),
        dest.into(),
    ];
    match compression {
        "solid" => cmd.extend(["--solid".into(), "--compress=LZMS".into()]),
        "lzx" => cmd.push("--compress=LZX".into()),
        _ => cmd.push("--compress=none".into()),
    }
    Ok(cmd)
}

fn wim_quote(path: &str) -> String {
    if path.contains([' ', '\t', '"']) {
        format!("\"{}\"", path.replace('"', ""))
    } else {
        path.to_string()
    }
}

fn norm_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() && !path.is_absolute() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn abs_path(path: &str) -> PathBuf {
    let path = Path::new(path);
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    norm_path(&abs)
}

fn base_name(directory: &str) -> String {
    norm_path(Path::new(directory))
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("drivers")
        .to_string()
}

/// `--dereference` would copy a link target from outside the chosen driver folder.
fn require_driver_links_inside(directory: &Path) -> Result<(), CliErr> {
    let root = std::fs::canonicalize(directory).map_err(|e| {
        die(format!(
            "Driver directory not found: {}: {e}",
            directory.display()
        ))
    })?;
    fn walk(path: &Path, root: &Path, directory: &Path) -> Result<(), CliErr> {
        let entries = std::fs::read_dir(path).map_err(|e| {
            die(format!(
                "Driver directory not found: {}: {e}",
                directory.display()
            ))
        })?;
        for entry in entries {
            let entry = entry.map_err(|e| {
                die(format!(
                    "Driver directory not found: {}: {e}",
                    directory.display()
                ))
            })?;
            let p = entry.path();
            let meta = std::fs::symlink_metadata(&p).map_err(|e| {
                die(format!(
                    "Driver directory not found: {}: {e}",
                    directory.display()
                ))
            })?;
            if meta.file_type().is_symlink() {
                let target = std::fs::canonicalize(&p).map_err(|_| {
                    die(format!(
                        "Driver link points outside {}: {}",
                        directory.display(),
                        p.display()
                    ))
                })?;
                if !target.starts_with(root) {
                    return Err(die(format!(
                        "Driver link points outside {}: {}",
                        directory.display(),
                        p.display()
                    )));
                }
            } else if meta.is_dir() {
                walk(&p, root, directory)?;
            }
        }
        Ok(())
    }
    walk(directory, &root, directory)
}

fn driver_names(driver_dirs: &[String]) -> Result<Vec<(String, String)>, CliErr> {
    let mut used = std::collections::HashSet::new();
    let mut out = Vec::new();
    for directory in driver_dirs {
        let base = base_name(directory);
        let mut name = base.clone();
        let mut n = 2u32;
        while used.contains(&name.to_lowercase()) {
            name = format!("{base}-{n}");
            n += 1;
        }
        used.insert(name.to_lowercase());
        // Same folder the kernel opens for link/.., not the string-normalized path.
        let absolute = std::fs::canonicalize(directory).unwrap_or_else(|_| abs_path(directory));
        out.push((name, path_str(&absolute)?));
    }
    Ok(out)
}

fn wim_update_lines(
    script_path: &str,
    driver_dirs: &[String],
    remove_onedrive: bool,
) -> Result<Vec<String>, CliErr> {
    let mut lines = Vec::new();
    if remove_onedrive {
        for path in ONEDRIVE_SETUP {
            lines.push(format!("delete --force {path}"));
        }
    }
    lines.push(format!(
        "add {} /Windows/Setup/Scripts/tuxutil-setup.ps1",
        wim_quote(script_path)
    ));
    for (name, directory) in driver_names(driver_dirs)? {
        lines.push(format!(
            // A linked file or folder would be a dead link in the image.
            "add --dereference {} {}",
            wim_quote(&directory),
            wim_quote(&format!("/Drivers/{name}"))
        ));
    }
    Ok(lines)
}

pub fn choose_boot_files(root: &Path) -> Result<(PathBuf, PathBuf, String), String> {
    let bios = root.join("boot").join("etfsboot.com");
    let noprompt = root
        .join("efi")
        .join("microsoft")
        .join("boot")
        .join("efisys_noprompt.bin");
    let regular = root
        .join("efi")
        .join("microsoft")
        .join("boot")
        .join("efisys.bin");
    if !bios.is_file() {
        return Err(format!("BIOS boot record not found: {}", bios.display()));
    }
    // The prompting image on purpose. No-prompt reboots back into Setup when the
    // disc is still first in the boot order, which is the normal case in a VM.
    let uefi = if regular.is_file() {
        regular.clone()
    } else {
        noprompt.clone()
    };
    if !uefi.is_file() {
        return Err(format!(
            "UEFI boot record not found: tried {} and {}",
            noprompt.display(),
            regular.display()
        ));
    }
    let rel = uefi
        .strip_prefix(root)
        .unwrap_or(&uefi)
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    Ok((bios, uefi, rel))
}

fn xorriso_argv(extract_dir: &str, output_path: &str, label: &str, uefi_rel: &str) -> Vec<String> {
    // No -boot-load-size on the UEFI image: a short load size truncates efisys.bin.
    argv(&[
        "xorriso",
        "-as",
        "mkisofs",
        "-iso-level",
        "3",
        "-omit-version-number",
        "-omit-period",
        "-joliet",
        "-joliet-long",
        "-rational-rock",
        "-volid",
        label,
        "-b",
        "boot/etfsboot.com",
        "-no-emul-boot",
        "-boot-load-size",
        "8",
        "-eltorito-alt-boot",
        "-e",
        uefi_rel,
        "-no-emul-boot",
        "-o",
        output_path,
        extract_dir,
    ])
}

fn iso_label(iso_path: &Path) -> String {
    let fallback = || "TUXUTIL_WIN".to_string();
    let mut file = match std::fs::File::open(iso_path) {
        Ok(file) => file,
        Err(_) => return fallback(),
    };
    use std::io::{Read, Seek, SeekFrom};
    if file.seek(SeekFrom::Start(32768)).is_err() {
        return fallback();
    }
    let mut pvd = [0u8; 2048];
    let read = file.read(&mut pvd).unwrap_or(0);
    if read < 72 || &pvd[1..6] != b"CD001" {
        return fallback();
    }
    let raw = String::from_utf8_lossy(&pvd[40..72]);
    let label = raw.trim().trim_matches('\0').trim();
    let mut out = String::new();
    for ch in label.chars().take(32) {
        let code = ch as u32;
        // Python keeps only 32 < ord(ch) < 127. A space is replaced.
        if code > 32 && code < 127 {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        fallback()
    } else {
        out
    }
}

/// Python `\w`: a letter, number, or underscore.
fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// `spec` is a whole word in `haystack`. Both sides are already lowercased.
fn contains_word(haystack: &str, spec: &str) -> bool {
    if spec.is_empty() {
        return false;
    }
    let hay: Vec<char> = haystack.chars().collect();
    let needle: Vec<char> = spec.chars().collect();
    if needle.len() > hay.len() {
        return false;
    }
    for start in 0..=hay.len() - needle.len() {
        if hay[start..start + needle.len()] != needle[..] {
            continue;
        }
        let before = start == 0 || !is_word_char(hay[start - 1]);
        let after_at = start + needle.len();
        let after = after_at == hay.len() || !is_word_char(hay[after_at]);
        if before && after {
            return true;
        }
    }
    false
}

/// `install<digits>.swm`, the split pieces beside `install.swm`.
fn is_split_swm(lower: &str) -> bool {
    let Some(rest) = lower.strip_prefix("install") else {
        return false;
    };
    let Some(num) = rest.strip_suffix(".swm") else {
        return false;
    };
    !num.is_empty() && num.chars().all(|c| c.is_ascii_digit())
}

fn find_install_image(extract_dir: &Path) -> Result<PathBuf, CliErr> {
    let sources = extract_dir.join("sources");
    for name in ["install.wim", "install.esd"] {
        let path = sources.join(name);
        if path.is_file() && std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > 1024 * 1024 {
            return Ok(path);
        }
    }
    Err(die(
        "No install.wim or install.esd found in extracted ISO.".to_string()
    ))
}

fn clear_install_images(sources: &Path) -> Result<(), CliErr> {
    if !sources.is_dir() {
        return Ok(());
    }
    for entry in std::fs::read_dir(sources).map_err(io_err)? {
        let entry = entry.map_err(io_err)?;
        let name = entry.file_name();
        let lower = name.to_string_lossy().to_lowercase();
        if lower == "install.wim"
            || lower == "install.esd"
            || lower == "install.swm"
            || is_split_swm(&lower)
        {
            std::fs::remove_file(entry.path()).map_err(io_err)?;
        }
    }
    Ok(())
}

fn assert_under_limit(root: &Path) -> Result<(), CliErr> {
    let mut too_big = Vec::new();
    fn walk(dir: &Path, too_big: &mut Vec<String>) {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => return,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => walk(&path, too_big),
                Ok(kind) if kind.is_file() => match entry.metadata() {
                    Ok(meta) if meta.len() > ISO_FILE_LIMIT => {
                        too_big.push(format!("{} ({} bytes)", path.display(), meta.len()));
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }
    walk(root, &mut too_big);
    if !too_big.is_empty() {
        return Err(die(format!(
            "These files are over 4GB and Windows Setup cannot read them from this ISO: {}",
            too_big.join("; ")
        )));
    }
    Ok(())
}

fn copy_dir(src: &Path, dst: &Path) -> Result<(), CliErr> {
    std::fs::create_dir_all(dst).map_err(path_err(dst))?;
    for entry in std::fs::read_dir(src).map_err(path_err(src))? {
        check_interrupt()?;
        let entry = entry.map_err(path_err(src))?;
        let (from, to) = (entry.path(), dst.join(entry.file_name()));
        // Not entry.file_type(): a link to a folder is a folder here, as in Python.
        if from.is_dir() {
            copy_dir(&from, &to)?;
        } else {
            std::fs::copy(&from, &to).map_err(|err| {
                let (from, to) = (from.display(), to.display());
                die(format!("cannot copy {from} to {to}: {err}"))
            })?;
        }
    }
    Ok(())
}

fn stage_winpe_drivers(extract_dir: &Path, driver_dirs: &[String]) -> Result<(), CliErr> {
    if driver_dirs.is_empty() {
        return Ok(());
    }
    let dest_root = extract_dir.join("$WinPEDriver$");
    std::fs::create_dir_all(&dest_root).map_err(io_err)?;
    for (name, directory) in driver_names(driver_dirs)? {
        copy_dir(Path::new(&directory), &dest_root.join(name))?;
    }
    Ok(())
}

fn publish_or_split(
    src: &Path,
    sources: &Path,
    single_name: &str,
) -> Result<(String, u64), CliErr> {
    let size = std::fs::metadata(src).map_err(io_err)?.len();
    if size <= ISO_FILE_LIMIT {
        std::fs::rename(src, sources.join(single_name)).map_err(io_err)?;
        return Ok((single_name.to_string(), size));
    }
    // ponytail: Windows Setup does not install a split solid ESD. Caller must
    // pass a non-solid WIM when the solid image does not fit.
    let swm = sources.join("install.swm");
    let src_s = path_str(src)?;
    let swm_s = path_str(&swm)?;
    win_run(
        &argv(&["wimlib-imagex", "split", &src_s, &swm_s, SPLIT_MIB]),
        true,
        false,
        None,
        &[],
    )?;
    std::fs::remove_file(src).map_err(io_err)?;
    let mut parts = Vec::new();
    for entry in std::fs::read_dir(sources).map_err(io_err)? {
        let entry = entry.map_err(io_err)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let lower = name.to_lowercase();
        if lower == "install.swm" || is_split_swm(&lower) {
            parts.push(name);
        }
    }
    parts.sort();
    Ok((parts.join(" "), size))
}

fn path_str(path: &Path) -> Result<String, CliErr> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| die(format!("path is not valid UTF-8: {}", path.display())))
}

fn cache_dir() -> PathBuf {
    match std::env::var("XDG_CACHE_HOME") {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir).join("tuxutil"),
        _ => {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
            PathBuf::from(home).join(".cache").join("tuxutil")
        }
    }
}

struct DirGuard {
    path: PathBuf,
}

impl DirGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for DirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Create a scratch directory private to this user, like Python's
/// `tempfile.mkdtemp`: mode 0700 at creation, so the plaintext password in
/// autounattend.xml is not readable by other local users.
#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(dir)
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir(dir)
}

fn unique_dir(parent: &Path, prefix: &str) -> Result<PathBuf, CliErr> {
    std::fs::create_dir_all(parent).map_err(path_err(parent))?;
    for n in 0..100 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = parent.join(format!("{prefix}{nanos}-{n}"));
        match create_private_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(path_err(&dir)(err)),
        }
    }
    Err(die("could not create a work directory".to_string()))
}

fn get_editions(iso_path: &str) -> Result<Vec<Edition>, CliErr> {
    catch_interrupt();
    let dest = unique_dir(&cache_dir(), "winiso-info-")?;
    let _guard = DirGuard::new(dest.clone());
    for name in ["sources/install.wim", "sources/install.esd"] {
        let dest_s = path_str(&dest)?;
        let result = win_run(
            &argv(&["7z", "e", iso_path, &format!("-o{dest_s}"), name, "-y"]),
            false,
            true,
            None,
            &[],
        )?;
        let path = dest.join(Path::new(name).file_name().unwrap_or_default());
        let big =
            path.is_file() && std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > 1024 * 1024;
        if result.code == 0 && big {
            let info = win_run(
                &argv(&["wimlib-imagex", "info", &path_str(&path)?]),
                true,
                true,
                None,
                &[],
            )?;
            return parse_wiminfo(&info.stdout).map_err(die);
        }
    }
    Err(die(format!(
        "No install.wim or install.esd found in {iso_path}. Is this a Windows installation ISO?"
    )))
}

fn own_work_dir(work_dir: Option<&str>, output_path: &Path) -> Result<PathBuf, CliErr> {
    // An empty --work-dir value is unset, like Python's falsy "".
    let parent = match work_dir {
        Some(dir) if !dir.is_empty() => abs_path(dir),
        _ => output_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf(),
    };
    unique_dir(&parent, "tuxutil-winiso-")
}

/// The work directory of the build running in this process, if any. outln!
/// exits the process on a closed stdout without unwinding, which would skip
/// DirGuard::drop and leave the multi-GB work dir behind, so build_in also
/// registers an atexit handler (process::exit runs atexit handlers).
static EXIT_WORK_DIR: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

extern "C" fn remove_work_dir_at_exit() {
    if let Ok(mut slot) = EXIT_WORK_DIR.lock() {
        if let Some(dir) = slot.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_interrupt(_sig: i32) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

/// Ctrl+C and the GUI's Cancel send SIGINT to the whole process group. Dying on
/// it would skip DirGuard and AtomicOutput and leave gigabytes behind, so it is
/// only recorded: the running tool still dies (exec resets the handler), and
/// check_interrupt then stops the job through the normal error path.
fn catch_interrupt() {
    static REGISTER: std::sync::Once = std::sync::Once::new();
    REGISTER.call_once(|| unsafe {
        let handler = on_interrupt as *const () as libc::sighandler_t;
        // SIGHUP: the terminal was closed.
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // Stay immune when started that way (nohup, a script's background job).
            if libc::signal(sig, handler) == libc::SIG_IGN {
                libc::signal(sig, libc::SIG_IGN);
            }
        }
    });
}

/// ponytail: checked around tools and between copied files, so one huge driver
/// file still finishes first.
fn check_interrupt() -> Result<(), CliErr> {
    if INTERRUPTED.load(Ordering::Relaxed) {
        return Err(die("Interrupted."));
    }
    Ok(())
}

/// Removes `work` on drop, including when a later step returns early — and on
/// process::exit (closed stdout), via the atexit handler.
fn build_in(work: PathBuf, body: impl FnOnce(&Path) -> Result<(), CliErr>) -> Result<(), CliErr> {
    static REGISTER: std::sync::Once = std::sync::Once::new();
    REGISTER.call_once(|| unsafe {
        libc::atexit(remove_work_dir_at_exit);
    });
    catch_interrupt();
    if let Ok(mut slot) = EXIT_WORK_DIR.lock() {
        *slot = Some(work.clone());
    }
    let guard = DirGuard::new(work);
    body(&guard.path)
}

pub fn build_iso(
    iso_path: &str,
    output_path: &str,
    opts: &BuildOptions,
    work_dir: Option<&str>,
) -> Result<(), CliErr> {
    let iso_abs = abs_path(iso_path);
    let output_abs = abs_path(output_path);
    use std::os::unix::fs::MetadataExt;
    // The same file can have two paths, for example through a linked folder.
    let id = |path: &Path| std::fs::metadata(path).map(|md| (md.dev(), md.ino())).ok();
    if iso_abs == output_abs || id(&iso_abs).is_some_and(|iso| Some(iso) == id(&output_abs)) {
        return Err(die(
            "Output path must be different from input ISO path.".to_string()
        ));
    }
    let username = if opts.local_username.is_empty() {
        "User"
    } else {
        opts.local_username.as_str()
    };
    validate_username(username).map_err(die)?;
    if system::dry_run() {
        // ponytail: later steps depend on real files, so dry-run only states the plan.
        crate::outln!(
            "Would build {} from {}: extract with 7z, export one edition with wimlib-imagex, add autounattend.xml, write the ISO with xorriso.",
            output_abs.display(),
            iso_abs.display()
        );
        return Ok(());
    }
    system::require_tools(REQUIRED_TOOLS).map_err(die)?;
    let iso_s = path_str(&iso_abs)?;
    validate_iso(&iso_s)?;
    for directory in opts.driver_dirs.iter().flatten() {
        if !Path::new(directory).is_dir() {
            return Err(die(format!("Driver directory not found: {directory}")));
        }
        // Resolve first: link/.. is a different folder to the kernel than to abs_path.
        let resolved = std::fs::canonicalize(directory)
            .map_err(|e| die(format!("Driver directory not found: {directory}: {e}")))?;
        require_driver_links_inside(&resolved)?;
        // wim_quote cannot represent a literal quote in a WIM update path;
        // reject it here instead of sending wimlib a different directory.
        // Check the absolute path as well: a relative path gains a quote from
        // the current directory when that contains one.
        // The WIM update file is UTF-8, so a resolved name with other bytes is refused
        // instead of being rewritten to a different folder.
        let resolved_s = path_str(&resolved)?;
        let absolute = abs_path(directory);
        if directory.contains('"')
            || absolute.to_string_lossy().contains('"')
            || resolved_s.contains('"')
        {
            return Err(die(format!(
                "Driver directory path cannot be used in a WIM update (quotes are not supported): {directory}"
            )));
        }
        if directory.contains(['\n', '\r'])
            || absolute.to_string_lossy().contains(['\n', '\r'])
            || resolved_s.contains(['\n', '\r'])
        {
            return Err(die(format!(
                "Driver directory path cannot be used in a WIM update (line breaks are not supported): {directory}"
            )));
        }
    }
    if !matches!(opts.compression.as_str(), "solid" | "lzx" | "none") {
        return Err(die(format!("Unknown compression: {}", opts.compression)));
    }
    if let Some(parent) = output_abs.parent() {
        std::fs::create_dir_all(parent).map_err(path_err(parent))?;
    }
    let work = own_work_dir(work_dir, &output_abs)?;
    build_in(work, |work| {
        // The setup-script path lives under the work dir, so a quote in
        // --work-dir or the output parent would be stripped by wim_quote.
        if work.to_string_lossy().contains('"') {
            return Err(die(format!(
                "Work directory path cannot be used in a WIM update (quotes are not supported): {}",
                work.display()
            )));
        }
        if work.to_string_lossy().contains(['\n', '\r']) {
            return Err(die(format!(
                "Work directory path cannot be used in a WIM update (line breaks are not supported): {}",
                work.display()
            )));
        }
        // Copying a folder into itself goes on until the disk is full.
        let real = std::fs::canonicalize(work).map_err(io_err)?;
        for dir in opts.driver_dirs.iter().flatten() {
            if std::fs::canonicalize(dir).is_ok_and(|dir| real.starts_with(dir)) {
                return Err(die(format!(
                    "The driver folder {dir} contains the work folder. Save the ISO in another folder or pass --work-dir."
                )));
            }
        }
        check_disk_space(work, &iso_abs)?;
        do_build(&iso_abs, &output_abs, opts, work)
    })
}

/// Windows ignores case: an Autounattend.xml that came with the source ISO could be
/// the one Setup reads, and wipe a disk.
fn write_answer_file(dir: &Path, text: &str) -> Result<(), CliErr> {
    let name = "autounattend.xml";
    for entry in std::fs::read_dir(dir).map_err(io_err)? {
        let entry = entry.map_err(io_err)?;
        if entry.file_name().eq_ignore_ascii_case(name) {
            std::fs::remove_file(entry.path()).map_err(io_err)?;
        }
    }
    write_crlf(&dir.join(name), text, false)
}

fn write_crlf(path: &Path, text: &str, bom: bool) -> Result<(), CliErr> {
    let mut bytes = Vec::new();
    if bom {
        bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    }
    for line in text.split_inclusive('\n') {
        if let Some(stripped) = line.strip_suffix('\n') {
            bytes.extend_from_slice(stripped.as_bytes());
            bytes.extend_from_slice(b"\r\n");
        } else {
            bytes.extend_from_slice(line.as_bytes());
        }
    }
    std::fs::write(path, bytes).map_err(io_err)
}

fn gb(bytes: u64, prec: usize) -> String {
    let value = bytes as f64 / 1024f64.powi(3);
    format!("{value:.prec$}")
}

fn do_build(
    iso_path: &Path,
    output_path: &Path,
    opts: &BuildOptions,
    work_dir: &Path,
) -> Result<(), CliErr> {
    let extract_dir = work_dir.join("extract");
    let iso_s = path_str(iso_path)?;
    let extract_s = path_str(&extract_dir)?;
    system::progress(0, "Extracting ISO contents...");
    win_run(
        &argv(&["7z", "x", &iso_s, &format!("-o{extract_s}"), "-y"]),
        true,
        false,
        None,
        &[],
    )?;

    system::progress(8, "Reading edition information...");
    let wim_path = find_install_image(&extract_dir)?;
    let info = win_run(
        &argv(&["wimlib-imagex", "info", &path_str(&wim_path)?]),
        true,
        true,
        None,
        &[],
    )?;
    let editions = parse_wiminfo(&info.stdout).map_err(die)?;
    let edition = resolve_edition(&editions, &opts.edition).map_err(die)?;
    crate::outln!(
        "Selected edition: {} (index {}, build {})",
        edition.name,
        edition.index,
        edition.build
    );

    let apps = get_apps_to_remove(opts);
    system::progress(12, &format!("Exporting {}...", edition.name));
    let new_wim = work_dir.join("install_new.wim");
    if new_wim.exists() {
        std::fs::remove_file(&new_wim).map_err(io_err)?;
    }
    let export = wim_export_argv(
        &path_str(&wim_path)?,
        edition.index,
        &path_str(&new_wim)?,
        "lzx",
    )
    .map_err(die)?;
    win_run(&export, true, false, None, &[])?;

    system::progress(35, "Updating image...");
    let scripts_dir = work_dir.join("scripts");
    std::fs::create_dir_all(&scripts_dir).map_err(io_err)?;
    let script_path = scripts_dir.join("tuxutil-setup.ps1");
    let script = generate_setup_script(
        &apps,
        opts.remove_onedrive,
        opts.remove_edge,
        opts.apply_tweaks,
        opts.driver_dirs.as_ref().is_some_and(|d| !d.is_empty()),
    );
    write_crlf(&script_path, &script, true)?;
    let update_lines = wim_update_lines(
        &path_str(&script_path)?,
        opts.driver_dirs.as_deref().unwrap_or(&[]),
        opts.remove_onedrive,
    )?;
    let update_text = joined(&update_lines);
    win_run(
        &argv(&["wimlib-imagex", "update", &path_str(&new_wim)?]),
        true,
        false,
        Some(&update_text),
        WIM_ENV,
    )?;
    let check_dir = work_dir.join("script-check");
    if check_dir.exists() {
        std::fs::remove_dir_all(&check_dir).map_err(io_err)?;
    }
    std::fs::create_dir_all(&check_dir).map_err(io_err)?;
    win_run(
        &argv(&[
            "wimlib-imagex",
            "extract",
            &path_str(&new_wim)?,
            "1",
            "/Windows/Setup/Scripts/tuxutil-setup.ps1",
            &format!("--dest-dir={}", path_str(&check_dir)?),
        ]),
        true,
        false,
        None,
        WIM_ENV,
    )?;

    let sources = extract_dir.join("sources");
    clear_install_images(&sources)?;
    system::progress(40, "Compressing image (this may take a while)...");
    let (name, size) = if opts.compression == "solid" {
        let esd = work_dir.join("install_solid.esd");
        if esd.exists() {
            std::fs::remove_file(&esd).map_err(io_err)?;
        }
        let export =
            wim_export_argv(&path_str(&new_wim)?, 1, &path_str(&esd)?, "solid").map_err(die)?;
        win_run(&export, true, false, None, &[])?;
        if std::fs::metadata(&esd).map_err(io_err)?.len() <= ISO_FILE_LIMIT {
            std::fs::remove_file(&new_wim).map_err(io_err)?;
            publish_or_split(&esd, &sources, "install.esd")?
        } else {
            std::fs::remove_file(&esd).map_err(io_err)?;
            crate::outln!("Solid image is over 4GB; splitting a non-solid WIM for Setup.");
            publish_or_split(&new_wim, &sources, "install.wim")?
        }
    } else if opts.compression == "lzx" {
        publish_or_split(&new_wim, &sources, "install.wim")?
    } else {
        let plain = work_dir.join("install_none.wim");
        if plain.exists() {
            std::fs::remove_file(&plain).map_err(io_err)?;
        }
        let export =
            wim_export_argv(&path_str(&new_wim)?, 1, &path_str(&plain)?, "none").map_err(die)?;
        win_run(&export, true, false, None, &[])?;
        std::fs::remove_file(&new_wim).map_err(io_err)?;
        publish_or_split(&plain, &sources, "install.wim")?
    };
    crate::outln!("Install image: {name} (source image bytes before split/move: {size})");

    // Before autounattend.xml: a build killed during this long copy must not
    // leave the account password behind in the work dir.
    if let Some(dirs) = &opts.driver_dirs {
        if !dirs.is_empty() {
            system::progress(68, "Copying drivers to $WinPEDriver$...");
            stage_winpe_drivers(&extract_dir, dirs)?;
        }
    }
    system::progress(70, "Writing autounattend.xml...");
    write_answer_file(&extract_dir, &generate_autounattend(&edition, opts))?;
    if !edition.edition_id.is_empty() {
        let ei = sources.join("ei.cfg");
        std::fs::write(
            ei,
            format!(
                "[EditionID]\r\n{}\r\n[Channel]\r\nRetail\r\n[VL]\r\n0\r\n",
                edition.edition_id
            ),
        )
        .map_err(io_err)?;
    }
    assert_under_limit(&extract_dir)?;
    let (bios, _uefi, uefi_rel) = choose_boot_files(&extract_dir).map_err(die)?;
    let label = iso_label(iso_path);
    crate::outln!(
        "Boot records: BIOS {}, UEFI {uefi_rel}, label {label}",
        bios.display()
    );

    system::progress(75, "Creating ISO...");
    let partial = system::AtomicOutput::new(output_path).map_err(io_err)?;
    win_run(
        &xorriso_argv(&extract_s, &path_str(partial.partial())?, &label, &uefi_rel),
        true,
        false,
        None,
        &[],
    )?;
    partial.commit().map_err(path_err(output_path))?;

    system::progress(95, "Cleaning up...");
    let _ = std::fs::remove_dir_all(work_dir);
    let output_size = std::fs::metadata(output_path).map_err(io_err)?.len();
    let original = std::fs::metadata(iso_path).map_err(io_err)?.len();
    system::progress(
        100,
        &format!(
            "Done. {} ({:.2} GB)",
            output_path.display(),
            gb_f64(output_size)
        ),
    );
    crate::outln!(
        "Build complete: {}\n  Size: {:.2} GB (original: {:.2} GB)",
        output_path.display(),
        gb_f64(output_size),
        gb_f64(original)
    );
    Ok(())
}

fn gb_f64(bytes: u64) -> f64 {
    bytes as f64 / 1024f64.powi(3)
}

/// Flatten repeated flags, each of which may itself be comma-separated.
/// `None` means the flag was not given; an explicitly empty value stays an empty list.
fn flat(values: Option<&[String]>) -> Option<Vec<String>> {
    let values = values?;
    let mut parts = Vec::new();
    for value in values {
        for part in value.split(',') {
            let part = part.trim();
            if !part.is_empty() {
                parts.push(part.to_string());
            }
        }
    }
    Some(parts)
}

/// Read and remove `TUXUTIL_PASSWORD` so child tools never inherit it.
fn take_env_password() -> String {
    let value = std::env::var("TUXUTIL_PASSWORD").unwrap_or_default();
    std::env::remove_var("TUXUTIL_PASSWORD");
    value
}

pub fn options_from_cli(args: &BuildCli) -> BuildOptions {
    let env_password = take_env_password();
    options_from_parts(args, env_password)
}

fn options_from_parts(args: &BuildCli, env_password: String) -> BuildOptions {
    BuildOptions {
        edition: args.edition.clone(),
        remove_apps: flat(args.remove_apps.as_deref()),
        keep_apps: flat(args.keep_apps.as_deref()),
        remove_onedrive: !args.no_remove_onedrive,
        remove_edge: args.remove_edge,
        apply_tweaks: !args.no_tweaks,
        bypass_requirements: !args.no_bypass,
        local_username: args.username.clone(),
        local_password: if args.password.is_empty() {
            env_password
        } else {
            args.password.clone()
        },
        locale: args.locale.clone(),
        keyboard: args.keyboard.clone(),
        timezone: args.timezone.clone(),
        driver_dirs: flat(args.drivers.as_deref()),
        disable_hibernation: !args.no_disable_hibernation,
        compact_os: args.compact_os,
        compression: args.compression.clone(),
        wipe_disk: args.wipe_disk,
    }
}

fn default_bloat() -> Vec<String> {
    BLOAT_APPS
        .iter()
        .filter(|(_, default)| *default)
        .map(|(name, _)| (*name).to_string())
        .collect()
}

fn option_row(
    flag: &str,
    kind: &str,
    label: &str,
    help: &str,
    default: Value,
    choices: Option<Vec<&str>>,
) -> Value {
    let mut row = json!({
        "flag": flag,
        "type": kind,
        "label": label,
        "help": help,
        "default": default,
    });
    if let Some(choices) = choices {
        row["choices"] = json!(choices);
    }
    row
}

pub fn option_table() -> Vec<Value> {
    vec![
        option_row(
            "--edition",
            "str",
            "Windows Edition",
            "Edition to keep (name or index). Default: Pro if present, else first.",
            json!(""),
            Some(vec![]),
        ),
        option_row(
            "--remove-apps",
            "list",
            "Apps to Remove",
            "App package names to remove. Replaces the default bloat list when set; an empty value (--remove-apps=) removes nothing.",
            json!(default_bloat()),
            None,
        ),
        option_row(
            "--keep-apps",
            "list",
            "Apps to Keep",
            "Apps to keep even if in the default removal list.",
            json!([]),
            None,
        ),
        option_row(
            "--no-remove-onedrive",
            "bool",
            "Keep OneDrive",
            "Don't remove OneDrive.",
            json!(false),
            None,
        ),
        option_row(
            "--remove-edge",
            "bool",
            "Remove Edge",
            "Remove Microsoft Edge (optional, off by default).",
            json!(false),
            None,
        ),
        option_row(
            "--no-tweaks",
            "bool",
            "Skip Tweaks",
            "Don't apply telemetry/Copilot/Recall/ads tweaks.",
            json!(false),
            None,
        ),
        option_row(
            "--no-bypass",
            "bool",
            "Skip Requirement Bypass",
            "Don't bypass TPM/Secure Boot/RAM/CPU checks.",
            json!(false),
            None,
        ),
        option_row(
            "--username",
            "str",
            "Local Username",
            "Local account username (default: User).",
            json!("User"),
            None,
        ),
        option_row(
            "--password",
            "str",
            "Local Password",
            "Optional. Stored in plain text in the ISO, so keep the ISO private.",
            json!(""),
            None,
        ),
        option_row(
            "--locale",
            "str",
            "Locale",
            "System locale (e.g. en-US). Default: from the source image.",
            json!(""),
            None,
        ),
        option_row(
            "--keyboard",
            "str",
            "Keyboard Layout",
            "Keyboard id (e.g. 0809:00000809). Default: from the source locale.",
            json!(""),
            None,
        ),
        option_row(
            "--timezone",
            "str",
            "Timezone",
            "Windows timezone name. Default: inferred from the source language.",
            json!(""),
            None,
        ),
        option_row(
            "--drivers",
            "list",
            "Driver Directories",
            "Directories of .inf drivers.",
            json!([]),
            None,
        ),
        option_row(
            "--no-disable-hibernation",
            "bool",
            "Keep Hibernation",
            "Don't disable hibernation.",
            json!(false),
            None,
        ),
        option_row(
            "--compact-os",
            "bool",
            "Compact OS",
            "Enable Compact OS during install.",
            json!(false),
            None,
        ),
        option_row(
            "--wipe-disk",
            "bool",
            "Fully Unattended: ERASE Disk 0",
            "DANGER: erases disk 0 with no prompt on any PC that boots this media. UEFI only. Off means Setup asks which disk to use.",
            json!(false),
            None,
        ),
        option_row(
            "--compression",
            "choice",
            "Image Compression",
            "solid (ESD/LZMS), lzx, or none. Files over 4GB are split into install*.swm.",
            json!("solid"),
            Some(vec!["solid", "lzx", "none"]),
        ),
        option_row(
            "--work-dir",
            "path",
            "Work Directory",
            "Directory for the build's temporary files. Default: a new folder next to the output ISO.",
            json!(""),
            Some(vec![]),
        ),
    ]
}

fn gb1(bytes: u64) -> String {
    gb(bytes, 1)
}

pub fn cmd_info(iso: &str, as_json: bool) -> Result<i32, CliErr> {
    let previous = system::dry_run();
    system::set_dry_run(false);
    let inspected = (|| {
        system::require_tools(&["7z", "wimlib-imagex"]).map_err(die)?;
        validate_iso(iso)?;
        get_editions(iso)
    })();
    system::set_dry_run(previous);
    let editions = inspected?;
    if as_json {
        let data = json!({
            "editions": editions.iter().map(|e| json!({
                "index": e.index,
                "name": e.name,
                "arch": e.arch,
                "size_bytes": e.size_bytes,
                "build": e.build,
            })).collect::<Vec<_>>()
        });
        crate::outln!("{}", serde_json::to_string_pretty(&data).unwrap());
    } else {
        crate::outln!("Found {} edition(s):", editions.len());
        for edition in &editions {
            crate::outln!(
                "  [{}] {} ({}, {} GB, build {})",
                edition.index,
                edition.name,
                edition.arch,
                gb1(edition.size_bytes),
                edition.build
            );
        }
    }
    Ok(0)
}

pub fn cmd_options(as_json: bool) -> Result<i32, CliErr> {
    let options = option_table();
    if as_json {
        crate::outln!("{}", serde_json::to_string_pretty(&options).unwrap());
    } else {
        for opt in &options {
            let flag = opt["flag"].as_str().unwrap_or("");
            let help = opt["help"].as_str().unwrap_or("");
            crate::outln!("  {flag:<30} {help}");
        }
    }
    Ok(0)
}

pub fn cmd_build(args: &BuildCli) -> Result<i32, CliErr> {
    let opts = options_from_cli(args);
    build_iso(&args.iso, &args.output, &opts, args.work_dir.as_deref())?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pro() -> Edition {
        Edition {
            index: 6,
            name: "Windows 11 Pro".into(),
            arch: "x86_64".into(),
            size_bytes: 26_000_000_000,
            build: "26100.1742".into(),
            edition_id: "Professional".into(),
            lang: "en-US".into(),
        }
    }

    const SAMPLE: &str = "\
WIM Information:
----------------
Path:           /tmp/install.wim
Image Count:    3

Index:                  1
Name:                   Windows 11 Home
Architecture:           x86_64
Total Bytes:            25739214235
Build:                  26100
Service Pack Build:     1742
Edition ID:             Core
Default Language:       en-US

Index:                  2
Name:                   Windows 11 Pro
Architecture:           x86_64
Total Bytes:            26779377698
Build:                  26100
Service Pack Build:     1742
Edition ID:             Professional
Default Language:       en-US

Index:                  3
Name:                   Windows 11 Pro N
Architecture:           x86_64
Total Bytes:            26046762311
Build:                  26100
Service Pack Build:     0
Edition ID:             ProfessionalN
Default Language:       en-US
";

    fn sample() -> Vec<Edition> {
        vec![
            Edition {
                index: 1,
                name: "Windows 11 Home".into(),
                arch: "x86_64".into(),
                size_bytes: 25_000_000_000,
                build: "26100".into(),
                edition_id: String::new(),
                lang: String::new(),
            },
            Edition {
                index: 2,
                name: "Windows 11 Pro".into(),
                arch: "x86_64".into(),
                size_bytes: 26_000_000_000,
                build: "26100".into(),
                edition_id: String::new(),
                lang: String::new(),
            },
            Edition {
                index: 3,
                name: "Windows 11 Pro N".into(),
                arch: "x86_64".into(),
                size_bytes: 26_000_000_000,
                build: "26100".into(),
                edition_id: String::new(),
                lang: String::new(),
            },
            Edition {
                index: 4,
                name: "Windows 11 Education".into(),
                arch: "x86_64".into(),
                size_bytes: 26_000_000_000,
                build: "26100".into(),
                edition_id: String::new(),
                lang: String::new(),
            },
            Edition {
                index: 5,
                name: "Windows 11 Pro Education".into(),
                arch: "x86_64".into(),
                size_bytes: 26_000_000_000,
                build: "26100".into(),
                edition_id: String::new(),
                lang: String::new(),
            },
            Edition {
                index: 6,
                name: "Windows 11 Pro for Workstations".into(),
                arch: "x86_64".into(),
                size_bytes: 26_000_000_000,
                build: "26100".into(),
                edition_id: String::new(),
                lang: String::new(),
            },
        ]
    }

    fn err(result: Result<(), String>) -> String {
        result.expect_err("expected an error").to_string()
    }

    #[test]
    fn xml_escape_matches_html_escape() {
        assert_eq!(xml_escape("hello"), "hello");
        assert_eq!(xml_escape("A&B"), "A&amp;B");
        assert_eq!(xml_escape("<script>"), "&lt;script&gt;");
        assert_eq!(xml_escape("say \"hi\""), "say &quot;hi&quot;");
        let escaped = xml_escape("Admin<>&\"User");
        assert!(!escaped.contains('<'));
        assert_eq!(escaped, "Admin&lt;&gt;&amp;&quot;User");
        let password = xml_escape("P@ss<w>&rd\"!");
        assert!(
            password.contains("&lt;") && password.contains("&amp;") && password.contains("&quot;")
        );
    }

    #[test]
    fn parse_wiminfo_sample() {
        let editions = parse_wiminfo(SAMPLE).unwrap();
        assert_eq!(editions.len(), 3);
        assert_eq!(
            editions.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["Windows 11 Home", "Windows 11 Pro", "Windows 11 Pro N"]
        );
        assert_eq!(
            editions.iter().map(|e| e.index).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert!(editions.iter().all(|e| e.arch == "x86_64"));
        assert_eq!(editions[0].size_bytes, 25739214235);
        assert_eq!(editions[0].build, "26100.1742");
        assert_eq!(editions[2].build, "26100");
        assert_eq!(editions[0].edition_id, "Core");
        assert_eq!(editions[1].edition_id, "Professional");
        assert!(parse_wiminfo("").unwrap().is_empty());
    }

    #[test]
    fn resolve_edition_rules() {
        let editions = sample();
        assert_eq!(
            resolve_edition(&editions, "").unwrap().name,
            "Windows 11 Pro"
        );
        assert_eq!(
            resolve_edition(
                &editions[0..1]
                    .iter()
                    .chain(editions[3..4].iter())
                    .cloned()
                    .collect::<Vec<_>>(),
                ""
            )
            .unwrap()
            .name,
            "Windows 11 Home"
        );
        assert_eq!(
            resolve_edition(&editions, "4").unwrap().name,
            "Windows 11 Education"
        );
        // Python's int() accepts any Unicode decimal digit, surrounding
        // whitespace, and single underscores between digits.
        assert_eq!(
            resolve_edition(&editions, "４").unwrap().name,
            "Windows 11 Education"
        );
        assert_eq!(
            resolve_edition(&editions, " ２ ").unwrap().name,
            "Windows 11 Pro"
        );
        assert!(resolve_edition(&editions, "1_0")
            .unwrap_err()
            .contains("index 10"));
        assert!(resolve_edition(&editions, "-1")
            .unwrap_err()
            .contains("index -1"));
        // Not an integer literal in Python either: falls through to name matching.
        assert!(resolve_edition(&editions, "+-1")
            .unwrap_err()
            .contains("No edition matching"));
        assert_eq!(
            resolve_edition(&editions, "Windows 11 Home").unwrap().name,
            "Windows 11 Home"
        );
        assert_eq!(
            resolve_edition(&editions, "Education").unwrap().name,
            "Windows 11 Education"
        );
        let ordered = vec![
            Edition {
                index: 1,
                name: "Windows 11 Pro for Workstations".into(),
                arch: "x86_64".into(),
                size_bytes: 1,
                build: "1".into(),
                edition_id: String::new(),
                lang: String::new(),
            },
            Edition {
                index: 2,
                name: "Windows 11 Pro N".into(),
                arch: "x86_64".into(),
                size_bytes: 1,
                build: "1".into(),
                edition_id: String::new(),
                lang: String::new(),
            },
            Edition {
                index: 3,
                name: "Windows 11 Pro".into(),
                arch: "x86_64".into(),
                size_bytes: 1,
                build: "1".into(),
                edition_id: String::new(),
                lang: String::new(),
            },
        ];
        assert_eq!(
            resolve_edition(&ordered, "Pro").unwrap().name,
            "Windows 11 Pro"
        );
        assert_eq!(
            resolve_edition(&editions, "N").unwrap().name,
            "Windows 11 Pro N"
        );
        assert!(resolve_edition(&editions, "99")
            .unwrap_err()
            .contains("index 99"));
        assert!(resolve_edition(&editions, "Enterprise")
            .unwrap_err()
            .contains("Enterprise"));
        assert!(resolve_edition(&[], "")
            .unwrap_err()
            .contains("No Windows editions"));
    }

    #[test]
    fn apps_and_flat() {
        let apps = get_apps_to_remove(&BuildOptions::default());
        assert!(apps.contains(&"Microsoft.BingNews".into()));
        assert!(apps.contains(&"Clipchamp.Clipchamp".into()));
        assert!(apps.contains(&"Microsoft.MicrosoftTeams".into()));
        assert!(!apps.contains(&"Microsoft.WindowsCalculator".into()));
        assert!(!apps.contains(&"Microsoft.Paint".into()));
        let explicit = BuildOptions {
            remove_apps: Some(vec!["MyApp1".into(), "MyApp2".into()]),
            ..BuildOptions::default()
        };
        assert_eq!(get_apps_to_remove(&explicit), ["MyApp1", "MyApp2"]);
        // What the GUI sends: the whole removal list plus the apps to keep.
        let both = BuildOptions {
            keep_apps: Some(vec!["myapp1".into()]),
            ..explicit
        };
        assert_eq!(get_apps_to_remove(&both), ["MyApp2"]);
        let keep = BuildOptions {
            keep_apps: Some(vec!["Microsoft.BingNews".into()]),
            ..BuildOptions::default()
        };
        let kept = get_apps_to_remove(&keep);
        assert!(!kept.iter().any(|a| a == "Microsoft.BingNews"));
        assert!(kept.iter().any(|a| a == "Clipchamp.Clipchamp"));
        let keep_teams = BuildOptions {
            keep_apps: Some(vec!["Microsoft.MicrosoftTeams".into()]),
            ..BuildOptions::default()
        };
        let kept_teams = get_apps_to_remove(&keep_teams);
        assert!(!kept_teams.iter().any(|a| a == "Microsoft.MicrosoftTeams"));
        // The '*MicrosoftTeams*' pattern would also match the kept package.
        assert!(!kept_teams.iter().any(|a| a == "MicrosoftTeams"));
        // The '*MSTeams*' pattern does not match it, so that entry stays.
        assert!(kept_teams.iter().any(|a| a == "MSTeams"));
        let empty = BuildOptions {
            remove_apps: Some(vec![]),
            ..BuildOptions::default()
        };
        assert!(get_apps_to_remove(&empty).is_empty());
        assert!(flat(None).is_none());
        assert_eq!(flat(Some(&["".into()])), Some(vec![]));
        assert_eq!(flat(Some(&[" , ".into()])), Some(vec![]));
        assert_eq!(
            flat(Some(&["a, b".into(), " c ".into()])),
            Some(vec!["a".into(), "b".into(), "c".into()])
        );
        assert_eq!(
            flat(Some(&["a, b".into(), " c ,".into()])),
            Some(vec!["a".into(), "b".into(), "c".into()])
        );
    }

    #[test]
    fn username_rules() {
        for name in ["con", "Prn", "AUX", "nul", "com1", "COM9", "lpt1", "LPT9"] {
            assert!(
                err(validate_username(name)).contains("is reserved by Windows"),
                "{name}"
            );
        }
        assert!(err(validate_username("Administrator")).contains("is reserved by Windows"));
        validate_username("alice").unwrap();
        for name in ["User", "Alice_01", "a b", "A&B"] {
            validate_username(name).unwrap();
        }
        for bad in [
            "aaaaaaaaaaaaaaaaaaaaa",
            "name.",
            " ",
            " alice",
            "alice ",
            "a/b",
            "a\\b",
            "a:b",
            "a\"b",
            "a<b",
            "a@b",
            // XML 1.0 cannot represent these, so the answer file would be invalid.
            "a\u{0}b",
            "a\u{1}b",
            "a\u{1f}b",
            "\u{fffe}",
            "\u{ffff}",
        ] {
            assert!(validate_username(bad).is_err(), "{bad:?}");
        }
        for bad in [
            "administrator",
            "Guest",
            "SYSTEM",
            "DefaultAccount",
            "WDAGUtilityAccount",
        ] {
            assert!(
                err(validate_username(bad))
                    .to_lowercase()
                    .contains("reserved"),
                "{bad}"
            );
        }
    }

    #[test]
    fn autounattend_contents() {
        let edition = pro();
        let mut opts = BuildOptions {
            local_username: "TestUser".into(),
            ..BuildOptions::default()
        };
        let xml = generate_autounattend(&edition, &opts);
        assert!(xml.contains(&format!("xmlns=\"{UNATTEND_NS}\"")));
        assert!(xml.contains("BypassTPMCheck"));
        assert!(xml.contains("BypassSecureBootCheck"));
        assert!(xml.contains("BypassRAMCheck"));
        assert!(xml.contains("BypassCPUCheck"));
        opts.bypass_requirements = false;
        assert!(!generate_autounattend(&edition, &opts).contains("BypassTPMCheck"));
        opts = BuildOptions {
            local_username: "Admin".into(),
            local_password: "Secret123".into(),
            ..BuildOptions::default()
        };
        let xml = generate_autounattend(&edition, &opts);
        assert!(xml.contains("<Name>Admin</Name>"));
        assert!(xml.contains("HideOnlineAccountScreens"));
        assert!(xml.contains("SkipMachineOOBE"));
        opts.local_password = "My<Secret>&Pass\"".into();
        let xml = generate_autounattend(&edition, &opts);
        assert!(xml.contains("My&lt;Secret&gt;&amp;Pass&quot;"));
        assert!(!xml.contains("My<Secret>"));
        opts.local_username = "User<>&\"Name".into();
        let xml = generate_autounattend(&edition, &opts);
        assert!(xml.contains("User&lt;&gt;&amp;&quot;Name"));
        assert!(xml.contains("xmlns:wcm=\"http://schemas.microsoft.com/WMIConfig/2002/State\""));
        assert!(xml.contains("wcm:action=\"add\""));
        assert!(generate_autounattend(
            &edition,
            &BuildOptions {
                disable_hibernation: true,
                ..BuildOptions::default()
            }
        )
        .contains("powercfg /h off"));
        assert!(!generate_autounattend(
            &edition,
            &BuildOptions {
                disable_hibernation: false,
                ..BuildOptions::default()
            }
        )
        .contains("powercfg"));
        assert!(generate_autounattend(
            &edition,
            &BuildOptions {
                compact_os: true,
                ..BuildOptions::default()
            }
        )
        .contains("compact /compactos:always"));
        let xml = generate_autounattend(
            &edition,
            &BuildOptions {
                locale: "de-DE".into(),
                keyboard: "0407:00000407".into(),
                timezone: "W. Europe Standard Time".into(),
                ..BuildOptions::default()
            },
        );
        assert!(
            xml.contains("de-DE")
                && xml.contains("0407:00000407")
                && xml.contains("W. Europe Standard Time")
        );
        let plain = generate_autounattend(&edition, &BuildOptions::default());
        for forbidden in [
            "DiskConfiguration",
            "WillWipeDisk",
            "<InstallTo>",
            "InstallToAvailablePartition",
        ] {
            assert!(!plain.contains(forbidden), "{forbidden}");
        }
        let wipe = generate_autounattend(
            &edition,
            &BuildOptions {
                wipe_disk: true,
                ..BuildOptions::default()
            },
        );
        assert!(wipe.contains("<WillWipeDisk>true</WillWipeDisk>"));
        assert!(wipe.contains("<Type>EFI</Type>"));
        assert!(wipe.contains("<PartitionID>3</PartitionID>"));
        let full = generate_autounattend(&edition, &BuildOptions::default());
        assert!(
            full.contains("pass=\"windowsPE\"")
                && full.contains("pass=\"specialize\"")
                && full.contains("pass=\"oobeSystem\"")
        );
        assert!(full.contains("tuxutil-setup.ps1"));
        assert!(
            full.contains("AllowTelemetry")
                && full.contains("TurnOffWindowsCopilot")
                && full.contains("DisableAIDataAnalysis")
        );
        assert!(!generate_autounattend(
            &edition,
            &BuildOptions {
                apply_tweaks: false,
                ..BuildOptions::default()
            }
        )
        .contains("AllowTelemetry"));
    }

    /// One root, every tag closed in order, no loose `<` or `&`.
    /// ponytail: knows only what the generator writes. Use a real XML parser once it
    /// writes comments, CDATA or self-closing tags.
    fn assert_well_formed(xml: &str) {
        let mut parts = xml.split('<');
        assert_eq!(parts.next(), Some(""));
        assert_eq!(
            parts.next(),
            Some("?xml version=\"1.0\" encoding=\"utf-8\"?>\n")
        );
        let (mut open, mut roots) = (Vec::new(), Vec::new());
        for part in parts {
            let (tag, text) = part.split_once('>').expect(part);
            if let Some(name) = tag.strip_prefix('/') {
                assert_eq!(open.pop(), Some(name), "<{part}");
            } else {
                if open.is_empty() {
                    roots.push(tag);
                }
                open.push(tag.split(' ').next().unwrap());
            }
            assert!(!open.is_empty() || text.trim().is_empty(), "<{part}");
            for entity in text.split('&').skip(1) {
                assert!(
                    ["amp;", "lt;", "gt;", "quot;", "#x27;"]
                        .iter()
                        .any(|known| entity.starts_with(known)),
                    "<{part}"
                );
            }
        }
        assert!(open.is_empty(), "never closed: {open:?}");
        assert_eq!(
            roots,
            [format!(
                "unattend xmlns=\"{UNATTEND_NS}\" xmlns:wcm=\"{WCM_NS}\""
            )]
        );
    }

    #[test]
    fn the_answer_file_is_well_formed_xml() {
        // Windows Setup can't use one that isn't.
        for opts in [
            BuildOptions::default(),
            BuildOptions {
                wipe_disk: true,
                compact_os: true,
                ..BuildOptions::default()
            },
            BuildOptions {
                bypass_requirements: false,
                apply_tweaks: false,
                disable_hibernation: false,
                ..BuildOptions::default()
            },
            BuildOptions {
                local_username: "User<>&\"'Name".into(),
                local_password: "</Value>&\"'".into(),
                locale: "<&".into(),
                keyboard: "<&".into(),
                timezone: "<&".into(),
                ..BuildOptions::default()
            },
        ] {
            assert_well_formed(&generate_autounattend(&pro(), &opts));
        }
        let edition = Edition {
            name: "Pro <R&D>".into(),
            ..pro()
        };
        assert_well_formed(&generate_autounattend(&edition, &BuildOptions::default()));
    }

    #[test]
    fn en_gb_locale_and_product_key() {
        let edition = Edition {
            index: 6,
            name: "Windows 11 Pro".into(),
            arch: "x86_64".into(),
            size_bytes: 1,
            build: "26300.9457".into(),
            edition_id: "Professional".into(),
            lang: "en-GB".into(),
        };
        let xml = generate_autounattend(&edition, &BuildOptions::default());
        assert!(xml.contains("en-GB"));
        assert!(xml.contains("0809:00000809"));
        assert!(xml.contains("GMT Standard Time"));
        assert!(xml.contains("VK7JG-NPHTM-C97JM-9MPGT-3V66T"));
        assert!(xml.contains("/IMAGE/NAME"));
        assert!(xml.contains("Windows 11 Pro"));
    }

    #[test]
    fn setup_script_sections() {
        let script = generate_setup_script(
            &["Microsoft.BingNews".into(), "Clipchamp.Clipchamp".into()],
            true,
            false,
            true,
            false,
        );
        assert!(script.contains("Microsoft.BingNews"));
        assert!(script.contains("Clipchamp.Clipchamp"));
        assert!(script.contains("Remove-AppxProvisionedPackage"));
        assert!(script.contains("OneDriveSetup.exe") && script.contains("/uninstall"));
        assert!(!generate_setup_script(&[], false, false, true, false).contains("OneDriveSetup"));
        assert!(generate_setup_script(&[], false, true, true, false).contains("--force-uninstall"));
        assert!(!generate_setup_script(&[], false, false, true, false).contains("force-uninstall"));
        let report = generate_setup_script(&["X".into()], false, false, true, false);
        assert!(
            report.contains("tuxutil-log.txt") && report.contains("Get-AppxProvisionedPackage")
        );
        let drives =
            generate_setup_script(&["Microsoft.BingNews".into()], true, false, true, false);
        assert!(
            !drives.contains("Get-Volume")
                && !drives.contains("[char[]]")
                && drives.contains("tuxutil-log.txt")
        );
        let first = generate_setup_script(&[], false, false, true, false);
        assert!(first.contains("Panther") && first.contains("unattend*.xml"));
        assert!(
            script.contains("reg.exe load")
                && script.contains("NTUSER.DAT")
                && script.contains("reg.exe unload")
        );
        let quiet = generate_setup_script(&[], false, false, false, false);
        assert!(!quiet.contains("reg.exe load") && !quiet.contains("OneDriveSetup"));
    }

    #[test]
    fn option_defaults_and_mapping() {
        let opts = BuildOptions::default();
        assert_eq!(opts.edition, "");
        assert!(
            opts.bypass_requirements
                && opts.remove_onedrive
                && opts.apply_tweaks
                && opts.disable_hibernation
        );
        assert!(!opts.remove_edge && !opts.compact_os);
        assert_eq!(opts.compression, "solid");
        assert_eq!(opts.local_username, "");
        assert_eq!(opts.local_password, "");
        let args = BuildCli {
            iso: "in.iso".into(),
            output: "out.iso".into(),
            edition: "6".into(),
            remove_apps: Some(vec!["Only.This".into()]),
            keep_apps: Some(vec!["Microsoft.BingNews".into()]),
            no_remove_onedrive: true,
            remove_edge: true,
            no_tweaks: true,
            no_bypass: true,
            username: "A&B".into(),
            password: "p<q".into(),
            locale: "de-DE".into(),
            keyboard: "0407:00000407".into(),
            timezone: "W. Europe Standard Time".into(),
            drivers: Some(vec!["/tmp/a,/tmp/b".into()]),
            no_disable_hibernation: false,
            compact_os: true,
            wipe_disk: false,
            compression: "lzx".into(),
            work_dir: None,
        };
        let opts = options_from_parts(&args, String::new());
        assert_eq!(opts.edition, "6");
        assert_eq!(opts.local_username, "A&B");
        assert_eq!(opts.local_password, "p<q");
        assert!(!format!("{opts:?}").contains("p<q"));
        let mut cleared = args;
        cleared.password.clear();
        assert_eq!(
            options_from_parts(&cleared, "from-env".into()).local_password,
            "from-env"
        );
        cleared.password = "from-flag".into();
        assert_eq!(
            options_from_parts(&cleared, "from-env".into()).local_password,
            "from-flag"
        );
        assert!(!opts.bypass_requirements && !opts.apply_tweaks && !opts.remove_onedrive);
        assert!(opts.remove_edge && opts.compact_os);
        assert_eq!(opts.compression, "lzx");
        assert_eq!(
            opts.driver_dirs,
            Some(vec!["/tmp/a".into(), "/tmp/b".into()])
        );
        assert_eq!(opts.remove_apps, Some(vec!["Only.This".into()]));
        assert_eq!(system::tool_package("7z", "arch"), "7zip");
        assert_eq!(system::tool_package("7z", "debian"), "p7zip-full");
        assert_eq!(system::tool_package("7z", "fedora"), "p7zip-plugins");
        assert_eq!(system::tool_package("7z", "suse"), "7zip");
    }

    #[test]
    fn options_json_shape() {
        let data = option_table();
        for opt in &data {
            for key in ["flag", "type", "label", "help", "default"] {
                assert!(opt.get(key).is_some(), "{key}");
            }
        }
        let flags: Vec<&str> = data.iter().map(|o| o["flag"].as_str().unwrap()).collect();
        for flag in [
            "--edition",
            "--username",
            "--compression",
            "--locale",
            "--drivers",
            "--compact-os",
        ] {
            assert!(flags.contains(&flag), "{flag}");
        }
        let work = data.iter().find(|o| o["flag"] == "--work-dir").unwrap();
        assert!(work["help"].as_str().unwrap().starts_with("Directory"));
    }

    #[test]
    fn boot_records_and_wim_commands() {
        let root = std::env::temp_dir().join(format!("tuxutil-winiso-boot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("efi/microsoft/boot")).unwrap();
        std::fs::create_dir_all(root.join("boot")).unwrap();
        std::fs::write(root.join("boot/etfsboot.com"), b"").unwrap();
        std::fs::write(root.join("efi/microsoft/boot/efisys_noprompt.bin"), b"").unwrap();
        std::fs::write(root.join("efi/microsoft/boot/efisys.bin"), b"").unwrap();
        let (_bios, uefi, rel) = choose_boot_files(&root).unwrap();
        assert!(
            uefi.ends_with("efi/microsoft/boot/efisys.bin") || uefi.ends_with("boot/efisys.bin")
        );
        assert_eq!(rel, "efi/microsoft/boot/efisys.bin");
        std::fs::remove_file(root.join("efi/microsoft/boot/efisys_noprompt.bin")).unwrap();
        let (_bios, uefi, rel) = choose_boot_files(&root).unwrap();
        assert!(uefi.ends_with("efisys.bin"));
        assert_eq!(rel, "efi/microsoft/boot/efisys.bin");
        std::fs::remove_file(root.join("boot/etfsboot.com")).unwrap();
        assert!(choose_boot_files(&root).is_err());
        let _ = std::fs::remove_dir_all(&root);

        let argv = xorriso_argv(
            "/work/extract",
            "/work/out.iso",
            "CCCOMA_X64FRE_EN-GB_DV9",
            "efi/microsoft/boot/efisys_noprompt.bin",
        );
        assert_eq!(argv[0], "xorriso");
        assert!(argv.iter().any(|a| a == "boot/etfsboot.com"));
        assert!(argv
            .iter()
            .any(|a| a == "efi/microsoft/boot/efisys_noprompt.bin"));
        assert!(!argv.iter().any(|a| a.eq_ignore_ascii_case("-udf")));
        let efi_at = argv
            .iter()
            .position(|a| a == "efi/microsoft/boot/efisys_noprompt.bin")
            .unwrap();
        assert_eq!(argv[efi_at - 1], "-e");
        assert!(!argv[efi_at..].contains(&"-boot-load-size".to_string()));
        assert!(argv.iter().any(|a| a == "-omit-version-number"));
        assert!(argv.iter().any(|a| a == "-omit-period"));

        let solid = wim_export_argv("src.wim", 6, "out.esd", "solid").unwrap();
        assert_eq!(
            &solid[..5],
            ["wimlib-imagex", "export", "src.wim", "6", "out.esd"]
        );
        assert!(
            solid.iter().any(|a| a == "--solid") && solid.iter().any(|a| a == "--compress=LZMS")
        );
        let lzx = wim_export_argv("src.wim", 1, "out.wim", "lzx").unwrap();
        assert!(lzx.iter().any(|a| a == "--compress=LZX") && !lzx.iter().any(|a| a == "--solid"));
        let none = wim_export_argv("src.wim", 1, "out.wim", "none").unwrap();
        assert!(none.iter().any(|a| a == "--compress=none"));
        assert!(wim_export_argv("a", 1, "b", "xz").is_err());

        let lines = wim_update_lines("/tmp/tuxutil-setup.ps1", &[], true).unwrap();
        let text = lines.join("\n");
        assert!(text.contains("delete --force /Windows/System32/OneDriveSetup.exe"));
        assert!(
            text.contains("add /tmp/tuxutil-setup.ps1 /Windows/Setup/Scripts/tuxutil-setup.ps1")
        );
        assert!(!text.contains("WindowsApps"));
        let kept = wim_update_lines("/tmp/tuxutil-setup.ps1", &["/drv/net".into()], false)
            .unwrap()
            .join("\n");
        assert!(!kept.contains("OneDrive"));
        assert!(kept.contains("add --dereference /drv/net /Drivers/net"));
        let secret = "p<q>&secret";
        let joined = wim_export_argv("src.wim", 1, "out.esd", "solid")
            .unwrap()
            .join(" ")
            + &argv.join(" ");
        assert!(!joined.contains(secret));
        let quoted = wim_update_lines("/s.ps1", &["/home/u/My Drivers".into()], false).unwrap();
        assert!(
            quoted
                .iter()
                .any(|l| l.contains("\"/home/u/My Drivers\"")
                    && l.contains("\"/Drivers/My Drivers\""))
        );
    }

    #[test]
    fn driver_copy_follows_linked_folders_and_names_what_failed() {
        let root = std::env::temp_dir().join(format!("tuxutil-winiso-drv-{}", uniq()));
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::fs::create_dir_all(root.join("drivers")).unwrap();
        std::fs::write(root.join("real/net.inf"), "x").unwrap();
        std::os::unix::fs::symlink("../real", root.join("drivers/net")).unwrap();
        copy_dir(&root.join("drivers"), &root.join("copy")).unwrap();
        assert!(root.join("copy/net/net.inf").is_file());

        std::os::unix::fs::symlink("gone", root.join("drivers/old.sys")).unwrap();
        let failed = [
            (
                copy_dir(&root.join("drivers"), &root.join("copy")),
                "drivers/old.sys to ",
            ),
            (
                unique_dir(&root.join("real/net.inf"), "w-").map(|_| ()),
                "real/net.inf: ",
            ),
        ];
        let _ = std::fs::remove_dir_all(&root);
        for (result, name) in failed {
            let text = format!("{:?}", result.unwrap_err());
            assert!(text.contains(name), "{text}");
        }
    }

    #[test]
    fn only_our_answer_file_is_left() {
        let dir = std::env::temp_dir().join(format!("tuxutil-winiso-answer-{}", uniq()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Autounattend.xml"), "<WillWipeDisk>").unwrap();
        write_answer_file(&dir, "ours\n").unwrap();
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        let text = std::fs::read_to_string(dir.join("autounattend.xml"));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(names, ["autounattend.xml"]);
        assert_eq!(text.unwrap(), "ours\r\n");
    }

    #[test]
    fn work_dir_disk_and_limit() {
        let folder = std::env::temp_dir().join(format!("tuxutil-winiso-work-{}", uniq()));
        std::fs::create_dir_all(&folder).unwrap();
        let own = own_work_dir(Some(&folder.to_string_lossy()), &folder.join("out.iso")).unwrap();
        assert_ne!(own, folder);
        assert_eq!(own.parent().unwrap(), folder.as_path());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&own).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "scratch dir must be private");
        }
        let _ = std::fs::remove_dir_all(&own);
        // An empty --work-dir value is unset: the output ISO's parent is used.
        let own = own_work_dir(Some(""), &folder.join("out.iso")).unwrap();
        assert_eq!(own.parent().unwrap(), folder.as_path());
        let _ = std::fs::remove_dir_all(&own);
        std::fs::create_dir_all(folder.join("out.iso.work")).unwrap();
        let own = own_work_dir(None, &folder.join("out.iso")).unwrap();
        assert_ne!(own, folder.join("out.iso.work"));
        assert_eq!(own.parent().unwrap(), folder.as_path());
        let _ = std::fs::remove_dir_all(&own);

        let fake = folder.join("fake.iso");
        std::fs::write(&fake, vec![b'x'; 1024]).unwrap();
        check_disk_space(&folder, &fake).unwrap();

        std::fs::write(folder.join("ok.iso"), vec![b'x'; 1024]).unwrap();
        let edge = folder.join("edge.wim");
        let file = std::fs::File::create(&edge).unwrap();
        file.set_len(ISO_FILE_LIMIT).unwrap();
        assert_under_limit(&folder).unwrap();
        drop(file);
        let big = folder.join("big.wim");
        let file = std::fs::File::create(&big).unwrap();
        file.set_len(ISO_FILE_LIMIT + 1).unwrap();
        let message = assert_under_limit(&folder).unwrap_err();
        let CliErr::Msg(message) = message else {
            panic!("expected a message")
        };
        assert!(message.contains("over 4GB") && message.contains("big.wim"));
        let err = build_iso(
            "/tmp/test.iso",
            "/tmp/test.iso",
            &BuildOptions::default(),
            None,
        )
        .unwrap_err();
        let CliErr::Msg(err) = err else {
            panic!("message")
        };
        assert!(err.contains("different from input"));
        let missing = validate_iso("/nonexistent/file.iso").unwrap_err();
        let CliErr::Msg(missing) = missing else {
            panic!("message")
        };
        assert!(missing.contains("ISO not found"));
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn a_driver_link_outside_the_folder_is_refused() {
        let folder = std::env::temp_dir().join(format!("tuxutil-winiso-drv-{}", uniq()));
        let drivers = folder.join("drivers");
        std::fs::create_dir_all(&drivers).unwrap();
        let outside = folder.join("secret");
        std::fs::write(&outside, b"nope").unwrap();
        std::os::unix::fs::symlink(&outside, drivers.join("link")).unwrap();
        let err = require_driver_links_inside(&drivers).unwrap_err();
        let CliErr::Msg(text) = err else {
            panic!("message")
        };
        assert!(text.contains("points outside"), "{text}");
        std::fs::remove_file(drivers.join("link")).unwrap();
        std::fs::write(drivers.join("inside"), b"ok").unwrap();
        std::os::unix::fs::symlink(drivers.join("inside"), drivers.join("link")).unwrap();
        require_driver_links_inside(&drivers).unwrap();
        let _ = std::fs::remove_dir_all(&folder);
    }

    fn uniq() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    }
}
