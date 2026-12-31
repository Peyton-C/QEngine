#pragma once

#include <QJsonObject>
#include <QMap>
#include <QPointF>
#include <QRectF>
#include <QString>

#include <filesystem>
#include <string>
#include <vector>

// Renderer-independent port of ui/src/Layout.hpp (from the ui branch at ff0a8e3).
// Positions and sizes are millimetres from the faceplate's top left so every
// device shares the same layout format without depending on SDL or ImGui.

struct Vec2 {
    float x = 0.0f;
    float y = 0.0f;
};

struct Vec4 {
    float x = 0.0f;
    float y = 0.0f;
    float z = 0.0f;
    float w = 0.0f;
};

struct Element {
    std::string id;   // empty for decoration
    int face = 0;     // index into Layout::faces
    std::string kind; // button, pad, knob, encoder, fader, jog, lcd, ...
    int relativeCc() const { return p["midi"].toObject()["cc"].toInt(-1); }
    QJsonObject p; // defaults for the kind, then the element's own fields
};

struct Face {
    std::string name;
    Vec4 rect = {0.0f, 0.0f, 100.0f, 100.0f}; // x, y, w, h in mm
    QJsonObject body;
};

struct Layout {
    std::string name;
    std::vector<std::string> products;
    Vec2 size = {100.0f, 100.0f}; // every face together, mm
    float labelSize = 2.4f;
    float textScale = 1.0f;
    int midiChannel = 0;
    bool ccLamps = false;

    std::vector<Face> faces;
    std::vector<Element> elements;
    QJsonObject bezel;

    std::string variant;
    std::vector<std::string> variants;

    std::filesystem::path path;
    std::filesystem::file_time_type mtime;

    const Element *findElement(const std::string &id) const;
};

bool loadLayout(const std::filesystem::path &path, Layout &out, std::string &error,
                const std::string &variant = "");

float num(const QJsonObject &p, const char *key, float fallback);
bool flag(const QJsonObject &p, const char *key, bool fallback = false);
std::string str(const QJsonObject &p, const char *key, const char *fallback = "");
Vec2 vec2(const QJsonObject &p, const char *key, Vec2 fallback = {0.0f, 0.0f});
Vec4 rect(const QJsonObject &p, const char *key);

// Variant keys are product codes. A variant inherits the base drawing, not
// its product association.
struct LayoutCatalog {
    QMap<QString, Layout> panels;
    QMap<QString, QString> names;
    explicit LayoutCatalog(QString directory);
};
