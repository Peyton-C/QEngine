#include "launch.h"
#include <QtCore>
#include <fcntl.h>
#include <sys/file.h>
#include <unistd.h>

namespace QEngine {
namespace {
using Env = QProcessEnvironment;
QString value(const Env &env, QString key, QString fallback = {}) {
    auto v = env.value(key);
    return v.isEmpty() ? fallback : v;
}
int number(QString input, int lo, int hi, QString key) {
    bool ok;
    int n = input.toInt(&ok);
    if (!ok || n < lo || n > hi)
        throw Error{"invalid " + key + ": " + input};
    return n;
}
QString escaped(QString s) { return s.replace(",", ",,"); }
QString find(QStringList candidates) {
    for (const auto &c : candidates) {
        if (c.isEmpty())
            continue;
        auto bin = QStandardPaths::findExecutable(c);
        if (!bin.isEmpty())
            return bin;
    }
    return {};
}
QString probe(QString bin, QStringList args, bool required = false, QByteArray input = {}) {
    QProcess p;
    p.setProcessChannelMode(QProcess::MergedChannels);
    p.setProcessEnvironment([] {
        auto e = Env::systemEnvironment();
        e.insert("LC_ALL", "C");
        return e;
    }());
    p.start(bin, args);
    if (!input.isEmpty())
        p.write(input);
    bool finished = p.waitForFinished(10000);
    if (!finished) {
        p.kill();
        p.waitForFinished();
    }
    QString output = QString::fromUtf8(p.readAll()).trimmed();
    if (required && (!finished || p.exitStatus() != QProcess::NormalExit || p.exitCode() != 0))
        throw Error{bin + ": " + (output.isEmpty() ? p.errorString() : output)};
    return output;
}
} // namespace
bool validDisplay(const QString &mode) {
    return QStringList{"sdl", "sdl-gl", "vnc", "egl-vnc", "none", "cocoa"}.contains(mode);
}
void lockInstance(QFile &lock, QString dir) {
    lock.setFileName(dir + "/.run.lock");
    if (!lock.open(QFile::Append) || flock(lock.handle(), LOCK_EX | LOCK_NB) != 0)
        throw Error{"cannot lock " + dir + ", missing, running or building"};
}
QString rootUuid(QString image) {
    auto bin = find({"dumpe2fs", "/sbin/dumpe2fs", "/usr/sbin/dumpe2fs",
                     "/opt/homebrew/opt/e2fsprogs/sbin/dumpe2fs"});
    if (bin.isEmpty())
        throw Error{"dumpe2fs not found (install e2fsprogs)"};
    auto info = probe(bin, {"-h", image}, true);
    auto uuid = QRegularExpression(R"(Filesystem UUID:\s*([a-fA-F0-9-]+))").match(info).captured(1);
    if (QUuid(uuid).isNull())
        throw Error{"cannot read filesystem UUID from " + image};
    return uuid;
}
namespace {
void instance(Env &env, QString path) {
    // Older instances used LAUNCHER. Read data assignments only, including
    // exported overrides, without evaluating the file as a program.
    for (QString key : {"MIDI_PORT", "ENGINE_VNC_PORT", "GPU_MAX_OUTPUTS", "SD_IMG"})
        env.remove(key);
    auto data = fields(path);
    for (auto it = data.cbegin(); it != data.cend(); ++it) {
        env.insert(it.key(), it.value());
    }
    if (env.value("DISPLAY_MODE").isEmpty()) {
        auto old = env.value("LAUNCHER");
        env.insert("DISPLAY_MODE", old.endsWith("_virgl.sh")   ? "sdl-gl"
                                   : old.endsWith("_vnc.sh")   ? "vnc"
                                   : old.endsWith("_macos.sh") ? "cocoa"
                                                               : "sdl");
    }
    for (QString key : {"ROOTFS_IMG", "DATA_IMG", "SD_IMG"}) {
        QString file = env.value(key);
        if (key == "SD_IMG" && file.isEmpty())
            continue;
        if (QFileInfo(file).size() <= 0)
            throw Error{"required image missing or empty: " + file};
    }
}

// QEMU can list an accelerator or display it cannot initialise. Start a
// paused, diskless board to check host access and the requested CPU mode.
bool canStart(const QString &bin, QStringList args) {
    try {
        probe(bin, QStringList{"-machine", "virt", "-nodefaults", "-S", "-monitor", "stdio"} + args,
              true, "quit\n");
        return true;
    } catch (const Error &) {
        return false;
    }
}
QString hostCpu(const QString &bin, bool armhf) {
    return armhf && QFileInfo(bin).fileName().contains("aarch64") ? "host,aarch64=off" : "host";
}
QString nativeAccelerator(const QString &bin, bool armhf) {
    const auto os = QSysInfo::kernelType(), host = QSysInfo::currentCpuArchitecture();
    QString accel;
    if (os == "darwin" && host == "arm64" && !armhf)
        accel = "hvf";
    if (os == "linux" && (host == "arm64" || (host == "arm" && armhf)))
        accel = "kvm";
    if (!accel.isEmpty() &&
        canStart(bin, {"-display", "none", "-accel", accel, "-cpu", hostCpu(bin, armhf)}))
        return accel;
    return {};
}
QString eglDisplay(const Env &env) {
    auto node =
        value(env, "RENDERNODE", QSysInfo::kernelType() == "darwin" ? "" : "/dev/dri/renderD128");
    return "egl-headless" + (node.isEmpty() ? QString() : ",rendernode=" + escaped(node));
}

struct Machine {
    QString bin, accel, cpu, kernel, initrd, mem, smp;
    bool rootstock = false;
};
Machine machine(const Env &env, QString build, QString image, bool armhf, QString requested,
                QStringList &messages) {
    Machine m;
    const QString arch = armhf ? "armhf" : "arm64";
    m.kernel = value(env, "KERNEL_IMG", build + "/vmlinuz-generic-" + arch);
    m.initrd = value(env, "INITRD_IMG", build + "/initrd-generic-" + arch);
    m.bin = env.value("QEMU_BIN");
    if (!requested.isEmpty() && !QStringList{"rootstock", "tcg", "kvm", "hvf"}.contains(requested))
        throw Error{"invalid accelerator: " + requested};
    m.accel = requested.isEmpty() ? env.value("ACCEL") : requested;
    if (m.accel.startsWith("rootstock,"))
        throw Error{"set ROOTSTOCK_MONITOR and ROOTSTOCK_STORE separately"};
    const auto os = QSysInfo::kernelType(), host = QSysInfo::currentCpuArchitecture();
    const QString rs = build + "/rootstock",
                  monitor = value(env, "ROOTSTOCK_MONITOR", rs + "/rootstock.bin");
    const bool compatible = os == "linux" && host == "x86_64" && !armhf;
    // Only the monitor's check covers KVM access, the CPU, clock and ABI.
    if (m.accel == "rootstock" || (m.accel.isEmpty() && compatible &&
                                   (QFile::exists(monitor) || env.contains("ROOTSTOCK_MONITOR")))) {
        if (!compatible)
            throw Error{"Rootstock requires an arm64 guest on x86_64 Linux"};
        try {
            QString bin =
                m.bin.isEmpty() ? find({rs + "/qemu-system-aarch64", "qemu-system-aarch64"}) : m.bin;
            if (bin.isEmpty() || !QFileInfo(monitor).isReadable() || !QFileInfo(monitor).size())
                throw Error{"missing Rootstock binary or monitor: " + monitor};
            if (env.value("QEMU_NET") != "off" &&
                !probe(bin, {"-machine", "virt", "-netdev", "help"}).split('\n').contains("user"))
                throw Error{bin + " lacks user networking"};
            const QString accel = "rootstock,monitor=" + escaped(monitor);
            probe(bin,
                  {"-machine", "none", "-nodefaults", "-display", "none", "-accel", accel + ",check=on"},
                  true);
            m.bin = bin;
            m.rootstock = true;
            m.accel = accel + ",store=" +
                      escaped(value(env, "ROOTSTOCK_STORE",
                                    QFileInfo(image).absolutePath() + "/rootstock.store"));
            auto kernel = build + "/vmlinuz-rootstock-arm64", initrd = build + "/initrd-rootstock-arm64";
            if (QFileInfo(kernel).size() > 0 && QFileInfo(initrd).size() > 0) {
                m.kernel = kernel;
                m.initrd = initrd;
            }
        } catch (const Error &e) {
            if (!m.accel.isEmpty())
                throw;
            messages << "WARNING: Rootstock unavailable, using TCG: " + e.message;
        }
    }
    if (m.bin.isEmpty()) {
        QStringList bins{build + "/qemu-virgl/prefix/bin/qemu-system-aarch64", "qemu-system-aarch64",
                         "/opt/homebrew/bin/qemu-system-aarch64", "/usr/local/bin/qemu-system-aarch64"};
        if (armhf)
            bins << "qemu-system-arm" << "/opt/homebrew/bin/qemu-system-arm";
        m.bin = find(bins);
    }
    if (m.bin.isEmpty())
        throw Error{"no QEMU binary for " + arch + " (set QEMU_BIN)"};
    if (m.accel.isEmpty()) {
        m.accel = nativeAccelerator(m.bin, armhf);
        if (m.accel.isEmpty())
            m.accel = "tcg";
    }
    const QString accel = m.accel.section(',', 0, 0);
    QString cpu = armhf ? "cortex-a15" : "max";
    if (accel == "kvm" || accel == "hvf")
        cpu = hostCpu(m.bin, armhf);
    m.cpu = value(env, "CPU", cpu);
    m.mem = value(env, "MEM", armhf ? "2048" : m.rootstock ? "3072" : "4096");
    if (armhf && m.mem.toLongLong() > 3072)
        throw Error{"armhf highmem=off limits MEM to 3072 MiB"};
    m.smp = value(env, "SMP", armhf || m.rootstock ? "4" : "8");
    return m;
}

QString displayMode(QString mode, QString gl, QString bin, QStringList &messages) {
    if (gl.isEmpty())
        gl = "auto";
    if (!QStringList{"auto", "on", "off"}.contains(gl))
        throw Error{"invalid VIRGL: " + gl};
    auto serves = [&](QString backend) {
        return probe(bin, {"-device", "help"}).contains("virtio-gpu-gl-pci") &&
               probe(bin, {"-display", "help"}).contains(backend);
    };
    if (mode.isEmpty())
        mode = QSysInfo::kernelType() == "darwin" ? (serves("egl-headless") ? "egl-vnc" : "cocoa")
                                                  : "sdl-gl";
    if (!validDisplay(mode))
        throw Error{"invalid display mode: " + mode};
    if (gl == "on") {
        if (mode == "sdl")
            mode = "sdl-gl";
        if (mode == "vnc" || mode == "cocoa")
            mode = "egl-vnc";
        if (mode == "none")
            messages << "WARNING: no GL variant for display none";
    }
    if (mode == "sdl-gl" || mode == "egl-vnc") {
        const QString fallback = mode == "sdl-gl" ? "sdl" : "vnc";
        if (gl == "off")
            return fallback;
        if (!serves(mode == "sdl-gl" ? "sdl" : "egl-headless")) {
            messages << "WARNING: " + bin + " cannot serve " + mode + ", falling back to " + fallback;
            return fallback;
        }
    }
    return mode;
}
void audio(QStringList &args, const Env &env, const Machine &m, bool armhf, bool legacy,
           QStringList &messages) {
    const bool mac = QSysInfo::kernelType() == "darwin";
    const QString id = mac ? "mac" : "host";
    QString backend = value(env, "AUDIODEV_BACKEND",
                            mac ? "coreaudio,out.frequency=48000" : "pipewire,timer-period=20000");
    QFile info(m.kernel + ".info");
    bool hda =
        !armhf || (info.open(QFile::ReadOnly) && info.readAll().split('\n').contains("KERNEL_HDA=1"));
    // Engine's capture pass replaces its playback default on duplex cards.
    // Legacy and older armhf kernels use a single virtio playback stream.
    if (hda && !legacy) {
        QString timer =
            probe(m.bin, {"-device", "hda-output,help"}).contains("use-timer") ? ",use-timer=false" : "";
        args << "-device" << "ich9-intel-hda" << "-device"
             << "hda-output,audiodev=" + id + timer + ",mixer=off";
    } else if (probe(m.bin, {"-device", "help"}).contains("virtio-sound-pci")) {
        args << "-device" << "virtio-sound-pci,streams=1,audiodev=" + id;
    } else
        messages << "WARNING: no virtio-sound-pci, guest has no host playback";
    args << "-audiodev" << backend + ",id=" + id;
}
} // namespace

QStringList availableAccelerators(const QString &root, bool armhf) {
    auto env = Env::systemEnvironment();
    const auto build = value(env, "BUILD_DIR", root + "/build");
    QStringList options, messages;
    // Rootstock may have its own QEMU. Its monitor check is authoritative.
    if (!armhf) {
        try {
            machine(env, build, {}, false, "rootstock", messages);
            options << "rootstock";
        } catch (const Error &) {
        }
    }
    try {
        auto bin = machine(env, build, {}, armhf, "tcg", messages).bin;
        auto native = nativeAccelerator(bin, armhf);
        if (!native.isEmpty())
            options << native;
        if (canStart(bin, {"-display", "none", "-accel", "tcg", "-cpu",
                           armhf ? "cortex-a15" : "max,aarch64=on"}))
            options << "tcg";
    } catch (const Error &) {
        // The desktop can still preview layouts without QEMU installed.
    }
    return options;
}

QemuCommand::QemuCommand(const QString &root, const Launch &opt, QString gl, const RunEndpoints &run) {
    auto env = Env::systemEnvironment();
    const bool managed = !run.id.isEmpty();
    if (!opt.instance.isEmpty()) {
        if (opt.instance.contains('/') || opt.instance == "." || opt.instance == "..")
            throw Error{"invalid_instance"};
        auto dir = root + "/build/instances/" + opt.instance;
        lockInstance(lock, dir);
        if (QFile::exists(dir + "/.build"))
            throw Error{"incomplete instance, rebuild " + opt.instance};
        instance(env, dir + "/instance.env");
    }
    if (managed) {
        if (opt.record)
            env.insert("AUDIODEV_BACKEND", "wav,path=" + escaped(run.directory) + "/capture.wav");
        else if (!opt.hostAudio && !env.contains("AUDIODEV_BACKEND"))
            env.insert("AUDIODEV_BACKEND", "none");
    }
    const QString arch = value(env, "ARCH", "arm64"), device = value(env, "DEVICE", "engine");
    const bool armhf = arch == "armhf";
    if (!armhf && arch != "arm64")
        throw Error{"unsupported ARCH: " + arch};
    if (!QStringList{"engine", "mpc", "mpc-sample", "headrush", "drummodule"}.contains(device))
        throw Error{"unsupported DEVICE: " + device};
    const auto build = value(env, "BUILD_DIR", root + "/build");
    QString image = value(env, "ROOTFS_IMG", build + "/rootfs_out.img");
    const auto m = machine(env, build, image, armhf, opt.accelerator, messages);
    program = m.bin;
    auto display = displayMode(opt.display.isEmpty() ? env.value("DISPLAY_MODE") : opt.display,
                               gl.isEmpty() ? env.value("VIRGL") : gl, program, messages);
    if (managed && display == "egl-vnc" &&
        !canStart(program, {"-display", eglDisplay(env), "-device", "virtio-gpu-gl-pci"})) {
        messages << "WARNING: cannot initialise EGL, falling back to vnc";
        display = "vnc";
    }
    const bool accelerated = display == "sdl-gl" || display == "egl-vnc";
    const bool vx5 = device == "headrush" && !armhf;
    const auto screen = value(env, "SCREEN",
                              device == "mpc-sample" ? "320x240"
                              : vx5                  ? "160x128"
                                                     : "1280x800")
                            .split('x');
    if (screen.size() != 2)
        throw Error{"invalid SCREEN"};
    const int width = number(screen[0], 1, 65535, "SCREEN"),
              height = number(screen[1], 1, 65535, "SCREEN");
    const int heads = number(value(env, "GPU_MAX_OUTPUTS", "1"), 1, 16, "GPU_MAX_OUTPUTS");
    settings = {{"accelerator", m.accel.section(',', 0, 0)},
                {"display", display},
                {"heads", heads},
                {"product", env.value("PRODUCT_CODE")}};
    QString virt = m.rootstock ? "virt,gic-version=3" : armhf ? "virt,highmem=off" : "virt,highmem=on";
    args << "-machine" << virt << "-accel" << m.accel << "-cpu" << m.cpu << "-m" << m.mem << "-smp"
         << m.smp;
    QString driver = accelerated ? "virtio-gpu-gl-pci" : "virtio-gpu-pci";
    QString gpu = driver + QString(",edid=off,xres=%1,yres=%2").arg(width).arg(height);
    if (heads > 1) {
        gpu += ",id=qengine-gpu,max_outputs=" + QString::number(heads);
        // Rootstock needs a mode per scanout. max_outputs alone leaves JP22's
        // second and third displays inactive.
        if (m.rootstock) {
            QJsonArray outputs;
            for (int i = 1; i <= heads; i++)
                outputs.append(QJsonObject{
                    {"name", "Virtual" + QString::number(i)}, {"xres", width}, {"yres", height}});
            gpu = QString::fromUtf8(QJsonDocument(QJsonObject{{"driver", driver},
                                                              {"id", "qengine-gpu"},
                                                              {"edid", false},
                                                              {"max_outputs", heads},
                                                              {"outputs", outputs}})
                                        .toJson(QJsonDocument::Compact));
        }
    }
    args << "-device" << gpu << "-device" << "usb-ehci" << "-device" << "qemu-xhci,id=xhci" << "-device"
         << "usb-kbd";
    for (int i = 0; i < heads; i++)
        args << "-device"
             << (heads == 1 ? "usb-tablet"
                            : "usb-tablet,display=qengine-gpu,head=" + QString::number(i));
    bool legacy = !env.value("ENGINE_VNC_PORT").isEmpty();
    if (env.value("QEMU_AUDIO") != "off" &&
        (device == "engine" || device == "mpc" || device == "mpc-sample" || vx5))
        audio(args, env, m, armhf, legacy, messages);
    args << "-kernel" << m.kernel << "-initrd" << m.initrd;
    auto disk = [&](QString name, QString path) {
        args << "-drive" << "if=none,file=" + escaped(path) + ",format=raw,id=" + name << "-device"
             << "virtio-blk-device,drive=" + name;
    };
    disk("hd", image);
    bool emmc = device == "drummodule" || (armhf && device != "engine");
    disk("data", value(env, "DATA_IMG", build + (emmc ? "/emmc.img" : "/data_disk.img")));
    if (!env.value("SD_IMG").isEmpty())
        disk("sd", env.value("SD_IMG"));
    if (!opt.fixture.isEmpty()) {
        if (!opt.snapshot || !QFileInfo(opt.fixture).isFile() || QFileInfo(opt.fixture).size() <= 0)
            throw Error{"invalid_fixture"};
        args << "-drive" << "if=none,file=" + escaped(opt.fixture) + ",format=raw,id=fixture,snapshot=on"
             << "-device" << "virtio-blk-device,drive=fixture,serial=qengine-fixture";
    }
    auto port = [&](QString name, QString key, QString fallback = {}) {
        QString raw = managed ? QString::number(run.ports.value(name)) : value(env, key, fallback);
        int n = number(raw, 1, 65535, key);
        settings[name] = n;
        return QString::number(n);
    };
    if (env.value("QEMU_NET") == "off")
        args << "-nic" << "none";
    else {
        QString net = "user,id=net0,hostfwd=tcp:127.0.0.1:" + port("ssh", "SSH_PORT", "2225") + "-:22";
        if (legacy)
            net += ",hostfwd=tcp:127.0.0.1:" + port("legacy", "ENGINE_VNC_PORT") + "-:5900";
        args << "-netdev" << net << "-device" << "virtio-net-pci,netdev=net0";
    }
    if (display == "egl-vnc")
        args << "-display" << eglDisplay(env);
    if (display == "vnc" || display == "egl-vnc") {
        int index = managed ? run.ports.value("vnc") - 5900
                            : number(value(env, "VNC_DISPLAY", "1"), 0, 59635, "VNC_DISPLAY");
        settings["vnc"] = 5900 + index;
        args << "-vnc" << "127.0.0.1:" + QString::number(index);
    } else
        args << "-display"
             << (display == "none"     ? display
                 : display == "sdl-gl" ? "sdl,gl=on,show-cursor=on"
                                       : display + ",show-cursor=on");
    QString rt = escaped(managed ? run.runtime : env.value("QENGINE_RUNTIME"));
    if (rt.isEmpty())
        args << "-serial" << value(env, "SERIAL", "mon:stdio");
    else
        args << "-qmp" << "unix:" + rt + "/qmp,server=on,wait=off" << "-chardev"
             << "socket,id=console,path=" + rt + "/serial,server=on,wait=off,logfile=" + rt +
                    "/console.log"
             << "-serial" << "chardev:console";
    if (managed)
        args << "-uuid" << run.id;
    if (!env.value("MIDI_PORT").isEmpty()) {
        args << "-device" << "virtio-serial-pci" << "-chardev"
             << "socket,id=midi,host=127.0.0.1,port=" + port("midi", "MIDI_PORT") + ",server=on,wait=off"
             << "-device" << "virtserialport,chardev=midi,name=org.qengine.midi";
    }
    if (managed && !legacy && heads == 1 && settings.contains("midi") && settings["product"] == "JP24") {
        args << "-chardev" << "socket,id=touch,path=" + rt + "/touch,server=on,wait=off" << "-device"
             << "virtserialport,chardev=touch,name=org.qengine.touch";
        settings["touch"] = run.runtime + "/touch";
    }
    if (managed) {
        if (opt.snapshot)
            args << "-snapshot";
    } else
        args << env.value("QEMU_EXTRA_ARGS").split(QRegularExpression("\\s+"), Qt::SkipEmptyParts);
    QString cmd = "root=UUID=" + rootUuid(image) + " rw rootwait console=ttyAMA0";
    if (armhf)
        cmd += " virtio_snd.pcm_periods_max=128";
    args << "-append" << cmd + " " + env.value("KERNEL_EXTRA_ARGS");
    messages << "=== accelerator: " + m.accel << "=== effective display: " + display
             << "=== kernel   : " + m.kernel;
    for (QString name : {"ssh", "vnc", "legacy", "midi"})
        if (settings.contains(name))
            messages << "=== " + (name == "legacy" ? "Engine VNC" : name) +
                            ": localhost:" + QString::number(settings[name].toInt());
}
void QemuCommand::exec() {
    if (lock.isOpen() && fcntl(lock.handle(), F_SETFD, 0) < 0)
        throw Error{"cannot inherit instance lock"};
    QList<QByteArray> bytes{QFile::encodeName(program)};
    for (auto &a : args)
        bytes << a.toLocal8Bit();
    QList<char *> argv;
    for (auto &s : bytes)
        argv << s.data();
    argv.append(nullptr);
    ::execvp(argv.first(), argv.data());
    throw Error{program + ": " + QString::fromLocal8Bit(strerror(errno))};
}
QJsonObject foreground(const Host &host, QStringList args, bool raw) {
    Launch opt;
    opt.display.clear();
    QString gl;
    bool dry = false;
    while (!args.isEmpty()) {
        QString k = args.takeFirst();
        if (k == "--dry-run")
            dry = true;
        else if (!raw && k == "--name" && !args.isEmpty())
            opt.instance = args.takeFirst();
        else if (k == "--accel" && !args.isEmpty())
            opt.accelerator = args.takeFirst();
        else if (k == "--display" && !args.isEmpty())
            opt.display = args.takeFirst();
        else if (k == "--gl" || k == "--no-gl")
            gl = k == "--gl" ? "on" : "off";
        else
            throw Error{"invalid option: " + k};
    }
    if (!raw && opt.instance.isEmpty())
        throw Error{"--name is required"};
    QemuCommand cmd(host.root, opt, gl);
    for (auto &line : cmd.messages)
        fprintf(stderr, "%s\n", qPrintable(line));
    if (dry)
        return {{"program", cmd.program},
                {"arguments", QJsonArray::fromStringList(cmd.args)},
                {"settings", cmd.settings}};
    cmd.exec();
}
} // namespace QEngine
