#include "Layout.hpp"
#include <QDebug>
#include <QDir>

#include <QFile>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonParseError>

#include <algorithm>
#include <cctype>
#include <cmath>
#include <unordered_map>

namespace fs = std::filesystem;

namespace {

// RFC 7396 JSON Merge Patch over QJsonObject, matching nlohmann::json::merge_patch.
QJsonValue mergePatchValue(const QJsonValue &target, const QJsonValue &patch) {
    if (!patch.isObject()) {
        return patch;
    }
    QJsonObject result = target.isObject() ? target.toObject() : QJsonObject{};
    const QJsonObject patchObj = patch.toObject();
    for (auto it = patchObj.begin(); it != patchObj.end(); ++it) {
        if (it.value().isNull()) {
            result.remove(it.key());
        } else {
            result.insert(it.key(), mergePatchValue(result.value(it.key()), it.value()));
        }
    }
    return result;
}

QJsonObject mergePatch(const QJsonObject &target, const QJsonObject &patch) {
    return mergePatchValue(target, patch).toObject();
}

// Strips // and /* */ comments outside string literals so layout JSONC files parse cleanly.
QByteArray stripJsonComments(const QByteArray &raw) {
    QByteArray out;
    out.reserve(raw.size());
    bool inString = false;
    bool escaped = false;
    const int n = raw.size();
    for (int i = 0; i < n; ++i) {
        const char c = raw[i];
        if (inString) {
            out.append(c);
            if (escaped) {
                escaped = false;
            } else if (c == '\\') {
                escaped = true;
            } else if (c == '"') {
                inString = false;
            }
            continue;
        }
        if (c == '"') {
            inString = true;
            out.append(c);
        } else if (c == '/' && i + 1 < n && raw[i + 1] == '/') {
            i += 2;
            while (i < n && raw[i] != '\n') {
                ++i;
            }
            if (i < n) {
                out.append('\n');
            }
        } else if (c == '/' && i + 1 < n && raw[i + 1] == '*') {
            i += 2;
            while (i + 1 < n && !(raw[i] == '*' && raw[i + 1] == '/')) {
                if (raw[i] == '\n') {
                    out.append('\n');
                }
                ++i;
            }
            ++i;
        } else {
            out.append(c);
        }
    }
    return out;
}

void offsetElement(QJsonObject &e, Vec2 offset) {
    for (const char *key : {"at", "from", "to"}) {
        const QString qk = QString::fromLatin1(key);
        if (e.contains(qk) && e.value(qk).isArray()) {
            QJsonArray a = e.value(qk).toArray();
            if (a.size() >= 2) {
                a[0] = a[0].toDouble() + offset.x;
                a[1] = a[1].toDouble() + offset.y;
                e.insert(qk, a);
            }
        }
    }
    if (e.contains("rect") && e.value("rect").isArray()) {
        QJsonArray r = e.value("rect").toArray();
        if (r.size() >= 4) {
            r[0] = r[0].toDouble() + offset.x;
            r[1] = r[1].toDouble() + offset.y;
            e.insert("rect", r);
        }
    }
}

void addElement(Layout &out, const QJsonObject &defaults, QJsonObject raw, int faceIndex) {
    const std::string kind = str(raw, "kind");
    QJsonObject merged;
    const QString kindKey = QString::fromStdString(kind);
    if (defaults.contains(kindKey) && defaults.value(kindKey).isObject()) {
        merged = defaults.value(kindKey).toObject();
    }
    merged = mergePatch(merged, raw);

    Element el;
    el.id = str(merged, "id");
    el.face = faceIndex;
    el.kind = kind;
    el.p = std::move(merged);
    out.elements.push_back(std::move(el));
}

bool loadFace(const QJsonObject &doc, const QJsonObject &defaults, const QJsonObject &templates,
              const std::string &name, Vec2 at, Layout &out, std::string &error) {
    const Vec2 size = vec2(doc, "size", {100.0f, 100.0f});
    Face face;
    face.name = name;
    face.rect = {at.x, at.y, size.x, size.y};
    face.body = doc.value("body").toObject();

    const int index = int(out.faces.size());
    out.faces.push_back(face);
    const std::string facePrefix = name == "top" ? "" : name + ".";

    auto place = [&](QJsonObject e, const std::string &prefix, Vec2 offset, int channel = -1) {
        offsetElement(e, {offset.x + at.x, offset.y + at.y});

        if (channel >= 0 && e.contains("midi") && e.value("midi").isObject()) {
            QJsonObject midi = e.value("midi").toObject();
            if (!midi.contains("ch")) {
                midi.insert("ch", channel);
                e.insert("midi", midi);
            }
        }

        if (e.contains("id") && e.value("id").isString()) {
            const std::string baseId = e.value("id").toString().toStdString();
            const std::string fullId = facePrefix + (prefix.empty() ? "" : prefix + ".") + baseId;
            e.insert("id", QString::fromStdString(fullId));
        }

        addElement(out, defaults, std::move(e), index);
    };

    const QJsonArray elements = doc.value("elements").toArray();
    for (const QJsonValue &val : elements) {
        const QJsonObject e = val.toObject();
        if (!e.contains("use")) {
            place(e, "", {0.0f, 0.0f});
            continue;
        }

        const QString useKey = e.value("use").toString();
        if (!templates.contains(useKey) || !templates.value(useKey).isArray()) {
            error = "no template named " + useKey.toStdString();
            return false;
        }

        const QJsonObject patch = e.value("patch").toObject();
        const std::string prefix = str(e, "prefix");
        const Vec2 offset = vec2(e, "offset");
        const int channel = e.contains("midi_channel") ? e.value("midi_channel").toInt(-1) : -1;

        for (const QJsonValue &tmplVal : templates.value(useKey).toArray()) {
            QJsonObject copy = tmplVal.toObject();
            if (copy.contains("id") && copy.value("id").isString()) {
                const QString idKey = copy.value("id").toString();
                if (patch.contains(idKey) && patch.value(idKey).isObject()) {
                    copy = mergePatch(copy, patch.value(idKey).toObject());
                }
            }
            place(std::move(copy), prefix, offset, channel);
        }
    }

    return true;
}

QJsonValue recolourValue(const QJsonValue &v, const std::unordered_map<std::string, std::string> &map) {
    if (v.isString()) {
        std::string lower = v.toString().toStdString();
        std::transform(lower.begin(), lower.end(), lower.begin(),
                       [](unsigned char ch) { return char(std::tolower(ch)); });
        auto it = map.find(lower);
        if (it != map.end()) {
            return QString::fromStdString(it->second);
        }
        return v;
    }
    if (v.isArray()) {
        QJsonArray a;
        for (const QJsonValue &child : v.toArray()) {
            a.append(recolourValue(child, map));
        }
        return a;
    }
    if (v.isObject()) {
        QJsonObject o;
        const QJsonObject src = v.toObject();
        for (auto it = src.begin(); it != src.end(); ++it) {
            o.insert(it.key(), recolourValue(it.value(), map));
        }
        return o;
    }
    return v;
}

void applyVariant(QJsonObject &doc, const QJsonObject &v) {
    for (auto it = v.begin(); it != v.end(); ++it) {
        if (it.key() == "colors" || it.key() == "elements" || it.key() == "add") {
            continue;
        }
        if (it.key() == "front" && doc.contains("front")) {
            doc.insert("front", mergePatch(doc.value("front").toObject(), it.value().toObject()));
        } else if (doc.contains(it.key()) && doc.value(it.key()).isObject() && it.value().isObject()) {
            doc.insert(it.key(), mergePatch(doc.value(it.key()).toObject(), it.value().toObject()));
        } else {
            doc.insert(it.key(), it.value());
        }
    }

    if (v.contains("colors") && v.value("colors").isObject()) {
        std::unordered_map<std::string, std::string> map;
        const QJsonObject colors = v.value("colors").toObject();
        for (auto it = colors.begin(); it != colors.end(); ++it) {
            std::string lower = it.key().toStdString();
            std::transform(lower.begin(), lower.end(), lower.begin(),
                           [](unsigned char ch) { return char(std::tolower(ch)); });
            map[lower] = it.value().toString().toStdString();
        }
        const QJsonValue variants = doc.take("variants");
        doc = recolourValue(doc, map).toObject();
        if (!variants.isUndefined()) {
            doc.insert("variants", variants);
        }
    }
}

} // namespace

const Element *Layout::findElement(const std::string &id) const {
    for (const Element &e : elements) {
        if (e.id == id) {
            return &e;
        }
    }
    return nullptr;
}

bool loadLayout(const fs::path &path, Layout &out, std::string &error, const std::string &variant) {
    QFile file(QString::fromStdString(path.string()));
    if (!file.open(QIODevice::ReadOnly)) {
        error = "cannot open " + path.string();
        return false;
    }

    QJsonParseError parseErr;
    const QJsonDocument jdoc = QJsonDocument::fromJson(stripJsonComments(file.readAll()), &parseErr);
    if (parseErr.error != QJsonParseError::NoError || !jdoc.isObject()) {
        error = path.filename().string() + ": " + parseErr.errorString().toStdString();
        return false;
    }

    QJsonObject doc = jdoc.object();
    Layout layout;
    layout.path = path;

    if (doc.contains("variants") && doc.value("variants").isObject()) {
        const QJsonObject vars = doc.value("variants").toObject();
        for (auto it = vars.begin(); it != vars.end(); ++it) {
            layout.variants.push_back(it.key().toStdString());
        }
    }

    QJsonObject variantDoc;
    if (!variant.empty()) {
        const QJsonObject vars = doc.value("variants").toObject();
        const QString vKey = QString::fromStdString(variant);
        if (!vars.contains(vKey) || !vars.value(vKey).isObject()) {
            error = path.filename().string() + ": no variant " + variant;
            return false;
        }
        variantDoc = vars.value(vKey).toObject();
        applyVariant(doc, variantDoc);
        layout.variant = variant;
    }

    layout.name = str(doc, "name", path.stem().string().c_str());
    for (const QJsonValue &pv : doc.value("products").toArray()) {
        layout.products.push_back(pv.toString().toStdString());
    }

    const QJsonObject fonts = doc.value("fonts").toObject();
    layout.labelSize = num(fonts, "label", 2.4f);
    layout.textScale = num(fonts, "scale", 1.0f);

    const QJsonObject midi = doc.value("midi").toObject();
    layout.midiChannel = midi.value("channel").toInt(0);
    layout.ccLamps = str(midi, "lamps") == "cc";
    layout.bezel = doc.value("bezel").toObject();

    const QJsonObject defaults = doc.value("defaults").toObject();
    const QJsonObject templates = doc.value("templates").toObject();

    if (!loadFace(doc, defaults, templates, "top", {0.0f, 0.0f}, layout, error)) {
        return false;
    }

    layout.size = vec2(doc, "size", {100.0f, 100.0f});

    if (doc.contains("front") && doc.value("front").isObject()) {
        const QJsonObject front = doc.value("front").toObject();
        const float gap = num(front, "gap", 12.0f);
        const Vec2 fsize = vec2(front, "size", {layout.size.x, 30.0f});
        const Vec2 at = {(layout.size.x - fsize.x) * 0.5f, layout.size.y + gap};
        if (!loadFace(front, defaults, templates, "front", at, layout, error)) {
            return false;
        }
        layout.size.x = std::max(layout.size.x, fsize.x);
        layout.size.y = at.y + fsize.y;
    }

    if (variantDoc.contains("elements") && variantDoc.value("elements").isObject()) {
        const QJsonObject patches = variantDoc.value("elements").toObject();
        for (Element &el : layout.elements) {
            const QString idKey = QString::fromStdString(el.id);
            if (!el.id.empty() && patches.contains(idKey) && patches.value(idKey).isObject()) {
                el.p = mergePatch(el.p, patches.value(idKey).toObject());
            }
        }
    }

    if (variantDoc.contains("add") && variantDoc.value("add").isArray()) {
        for (const QJsonValue &addVal : variantDoc.value("add").toArray()) {
            addElement(layout, defaults, addVal.toObject(), 0);
        }
    }

    std::error_code ec;
    layout.mtime = fs::last_write_time(path, ec);

    out = std::move(layout);
    return true;
}

float num(const QJsonObject &p, const char *key, float fallback) {
    const QJsonValue v = p.value(QString::fromLatin1(key));
    return v.isDouble() ? float(v.toDouble()) : fallback;
}

bool flag(const QJsonObject &p, const char *key, bool fallback) {
    const QJsonValue v = p.value(QString::fromLatin1(key));
    return v.isBool() ? v.toBool() : fallback;
}

std::string str(const QJsonObject &p, const char *key, const char *fallback) {
    const QJsonValue v = p.value(QString::fromLatin1(key));
    return v.isString() ? v.toString().toStdString() : std::string(fallback);
}

Vec2 vec2(const QJsonObject &p, const char *key, Vec2 fallback) {
    const QJsonValue v = p.value(QString::fromLatin1(key));
    if (v.isArray()) {
        const QJsonArray a = v.toArray();
        if (a.size() >= 2) {
            return {float(a[0].toDouble()), float(a[1].toDouble())};
        }
    } else if (v.isDouble()) {
        const float s = float(v.toDouble());
        return {s, s};
    }
    return fallback;
}

Vec4 rect(const QJsonObject &p, const char *key) {
    const QJsonValue v = p.value(QString::fromLatin1(key));
    if (v.isArray()) {
        const QJsonArray a = v.toArray();
        if (a.size() >= 4) {
            return {float(a[0].toDouble()), float(a[1].toDouble()), float(a[2].toDouble()),
                    float(a[3].toDouble())};
        }
    }
    return {0.0f, 0.0f, 0.0f, 0.0f};
}

LayoutCatalog::LayoutCatalog(QString directory) {
    QDir dir(directory);
    for (const auto &file : dir.entryList({"*.json"}, QDir::Files)) {
        auto path = dir.filePath(file).toStdString();
        auto add = [&](std::string code) {
            Layout source;
            std::string error;
            if (!loadLayout(path, source, error, code)) {
                qWarning() << QString::fromStdString(error);
                return std::vector<std::string>{};
            }
            auto name = QString::fromStdString(source.name);
            if (code.empty()) {
                for (const auto &product : source.products)
                    names[QString::fromStdString(product)] = name;
            } else {
                names[QString::fromStdString(code)] = name;
            }
            auto variants = source.variants;
            panels.insert(name, std::move(source));
            return variants;
        };
        for (const auto &code : add({}))
            add(code);
    }
}
