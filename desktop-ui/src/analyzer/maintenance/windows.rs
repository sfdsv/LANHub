use super::{Action, Rule};
use std::path::Path;

pub(super) fn rules(home: &Path) -> Vec<Rule> {
    let windows = std::env::var_os("SystemRoot")
        .filter(|root| !root.is_empty())
        .unwrap_or_else(|| r"C:\Windows".into());
    let windows = Path::new(&windows);
    let drive = windows.parent().unwrap_or(Path::new(r"C:\"));
    let local = home.join(r"AppData\Local");

    vec![
        Rule {
            name: "传递优化缓存".into(),
            hint: "在磁盘清理中选择「传递优化文件」".into(),
            path: windows.join(r"ServiceProfiles\NetworkService\AppData\Local\Microsoft\Windows\DeliveryOptimization\Cache"),
            action: Action::Cleanmgr,
        },
        Rule {
            name: "Windows 更新下载".into(),
            hint: "先完成待安装的更新，勿手动删除".into(),
            path: windows.join(r"SoftwareDistribution\Download"),
            action: Action::Storage,
        },
        Rule {
            name: "系统临时文件".into(),
            hint: "交由 Windows 筛选，保留正在使用的文件".into(),
            path: windows.join("Temp"),
            action: Action::Storage,
        },
        Rule {
            name: "DirectX 着色器缓存".into(),
            hint: "清理后首次运行游戏可能需要重新编译".into(),
            path: local.join("D3DSCache"),
            action: Action::Cleanmgr,
        },
        Rule {
            name: "资源管理器缓存".into(),
            hint: "含图标等数据，磁盘清理中只选「缩略图」".into(),
            path: local.join(r"Microsoft\Windows\Explorer"),
            action: Action::Cleanmgr,
        },
        Rule {
            name: "应用崩溃转储".into(),
            hint: "确认无需排查应用崩溃后再处理".into(),
            path: local.join("CrashDumps"),
            action: Action::Reveal,
        },
        Rule {
            name: "Windows 错误报告".into(),
            hint: "排查故障时请保留相关报告".into(),
            path: drive.join(r"ProgramData\Microsoft\Windows\WER"),
            action: Action::Cleanmgr,
        },
        Rule {
            name: "系统小型转储".into(),
            hint: "用于分析蓝屏原因，排障完成后再清理".into(),
            path: windows.join("Minidump"),
            action: Action::Cleanmgr,
        },
        Rule {
            name: "系统内存转储".into(),
            hint: "系统崩溃时的内存快照，排障期间保留".into(),
            path: windows.join("MEMORY.DMP"),
            action: Action::Cleanmgr,
        },
        Rule {
            name: "内核实时转储".into(),
            hint: "用于排查驱动或硬件故障，先核对再处理".into(),
            path: windows.join("LiveKernelReports"),
            action: Action::Reveal,
        },
        Rule {
            name: "以前的 Windows 安装".into(),
            hint: "删除后无法回退到之前的 Windows 版本".into(),
            path: drive.join("Windows.old"),
            action: Action::Storage,
        },
        Rule {
            name: "系统分页文件".into(),
            hint: "供虚拟内存和故障转储使用，由系统管理".into(),
            path: drive.join("pagefile.sys"),
            action: Action::Info,
        },
        Rule {
            name: "系统休眠文件".into(),
            hint: "供休眠或快速启动使用，请勿手动删除".into(),
            path: drive.join("hiberfil.sys"),
            action: Action::Info,
        },
        Rule {
            name: "用户临时文件".into(),
            hint: "关闭相关应用，核对系统建议的临时文件".into(),
            path: local.join("Temp"),
            action: Action::Storage,
        },
    ]
}
