// Phone Harness v1.0.0 — Pure C++20 Direct2D + DirectWrite + WIC PNG Asset Generator
// Generates all repository raster PNG assets deterministically with zero SVG and zero external deps.
// Build: tools/assetgen/build.ps1  (cl.exe /utf-8 /std:c++20 /O2 /W4 ... d2d1.lib dwrite.lib windowscodecs.lib ole32.lib)

#define NOMINMAX
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <d2d1.h>
#include <dwrite.h>
#include <wincodec.h>

#include <algorithm>
#include <cmath>
#include <cstdio>
#include <filesystem>
#include <stdexcept>
#include <string>
#include <vector>

template <typename T>
class ComPtr {
public:
    ComPtr() = default;
    ~ComPtr() { Reset(); }
    ComPtr(const ComPtr&) = delete;
    ComPtr& operator=(const ComPtr&) = delete;
    ComPtr(ComPtr&& o) noexcept : ptr_(o.ptr_) { o.ptr_ = nullptr; }
    ComPtr& operator=(ComPtr&& o) noexcept {
        if (this != &o) { Reset(); ptr_ = o.ptr_; o.ptr_ = nullptr; }
        return *this;
    }
    void Reset() {
        if (ptr_) { ptr_->Release(); ptr_ = nullptr; }
    }
    T* Get() const { return ptr_; }
    T* operator->() const { return ptr_; }
    T** GetAddressOf() { Reset(); return &ptr_; }
    T** operator&() { return GetAddressOf(); }
private:
    T* ptr_ = nullptr;
};

namespace {

constexpr float kPi = 3.14159265358979323846f;

D2D1_COLOR_F rgba(uint32_t hex, float a = 1.0f) {
    float r = ((hex >> 16) & 0xFF) / 255.0f;
    float g = ((hex >> 8) & 0xFF) / 255.0f;
    float b = (hex & 0xFF) / 255.0f;
    return D2D1::ColorF(r, g, b, a);
}

void check_hr(HRESULT hr, const char* what) {
    if (FAILED(hr)) {
        char buf[256];
        std::snprintf(buf, sizeof(buf), "%s failed (HRESULT 0x%08lX)", what, static_cast<unsigned long>(hr));
        throw std::runtime_error(buf);
    }
}

struct Theme {
    bool dark;
    uint32_t bg0;
    uint32_t bg1;
    uint32_t card0;
    uint32_t card1;
    uint32_t card_inner;
    uint32_t border;
    uint32_t border_strong;
    uint32_t text_primary;
    uint32_t text_secondary;
    uint32_t text_muted;
    uint32_t track_bg;
    uint32_t legacy_bar0;
    uint32_t legacy_bar1;
    uint32_t bar_v1_0;
    uint32_t bar_v1_1;
    uint32_t accent_ember;
    uint32_t accent_amber;
    uint32_t accent_cyan;
    uint32_t accent_emerald;
    uint32_t accent_violet;
    uint32_t accent_rose;
    float dot_alpha;
    float shadow_alpha;
};

Theme dark_theme() {
    return Theme{
        true,
        0x070B14, 0x0D1526,
        0x0F172A, 0x131F36,
        0x0A101E,
        0x22304A, 0x33476B,
        0xF8FAFC, 0xA8B8CF, 0x8899B2,
        0x162036,
        0x475569, 0x334155,
        0xFF6B35, 0xFF9F1C,
        0xFF8A5B, 0xFBBF24, 0x38BDF8, 0x34D399, 0xC084FC, 0xFB7185,
        0.10f, 0.32f
    };
}

Theme light_theme() {
    return Theme{
        false,
        0xF8FAFC, 0xEFF4FA,
        0xFFFFFF, 0xF8FAFC,
        0xF1F5F9,
        0xCBD5E1, 0x94A3B8,
        0x0F172A, 0x334155, 0x475569,
        0xE2E8F0,
        0x94A3B8, 0x64748B,
        0xEA580C, 0xF59E0B,
        0xC2410C, 0xB45309, 0x0369A1, 0x047857, 0x6D28D9, 0xBE123C,
        0.14f, 0.08f
    };
}

class GraphicsEngine {
public:
    GraphicsEngine() {
        check_hr(CoInitializeEx(nullptr, COINIT_MULTITHREADED), "CoInitializeEx");
        check_hr(D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, d2d_.GetAddressOf()), "D2D1CreateFactory");
        check_hr(
            DWriteCreateFactory(
                DWRITE_FACTORY_TYPE_SHARED,
                __uuidof(IDWriteFactory),
                reinterpret_cast<IUnknown**>(dwrite_.GetAddressOf())),
            "DWriteCreateFactory");
        check_hr(
            CoCreateInstance(
                CLSID_WICImagingFactory, nullptr, CLSCTX_INPROC_SERVER,
                IID_IWICImagingFactory, reinterpret_cast<void**>(wic_.GetAddressOf())),
            "CoCreateInstance(WIC)");

        D2D1_STROKE_STYLE_PROPERTIES ssp = D2D1::StrokeStyleProperties(
            D2D1_CAP_STYLE_ROUND, D2D1_CAP_STYLE_ROUND, D2D1_CAP_STYLE_ROUND,
            D2D1_LINE_JOIN_ROUND);
        check_hr(d2d_->CreateStrokeStyle(ssp, nullptr, 0, &round_stroke_), "CreateStrokeStyle");
    }

    ~GraphicsEngine() {
        round_stroke_.Reset();
        wic_.Reset();
        dwrite_.Reset();
        d2d_.Reset();
        CoUninitialize();
    }

    ID2D1Factory* d2d() const { return d2d_.Get(); }
    IDWriteFactory* dwrite() const { return dwrite_.Get(); }
    IWICImagingFactory* wic() const { return wic_.Get(); }
    ID2D1StrokeStyle* round_stroke() const { return round_stroke_.Get(); }

private:
    ComPtr<ID2D1Factory> d2d_;
    ComPtr<IDWriteFactory> dwrite_;
    ComPtr<IWICImagingFactory> wic_;
    ComPtr<ID2D1StrokeStyle> round_stroke_;
};

class Canvas {
public:
    Canvas(GraphicsEngine& eng, UINT width, UINT height)
        : eng_(eng), w_(static_cast<float>(width)), h_(static_cast<float>(height)) {
        check_hr(
            eng_.wic()->CreateBitmap(width, height, GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad, &bitmap_),
            "CreateBitmap");
        D2D1_RENDER_TARGET_PROPERTIES props = D2D1::RenderTargetProperties(
            D2D1_RENDER_TARGET_TYPE_DEFAULT,
            D2D1::PixelFormat(DXGI_FORMAT_B8G8R8A8_UNORM, D2D1_ALPHA_MODE_PREMULTIPLIED),
            96.0f, 96.0f);
        check_hr(eng_.d2d()->CreateWicBitmapRenderTarget(bitmap_.Get(), props, &rt_), "CreateWicBitmapRenderTarget");
        rt_->SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        rt_->SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        rt_->BeginDraw();
        rt_->Clear(D2D1::ColorF(0, 0, 0, 0));
    }

    float width() const { return w_; }
    float height() const { return h_; }
    ID2D1RenderTarget* rt() const { return rt_.Get(); }
    GraphicsEngine& eng() const { return eng_; }

    ComPtr<ID2D1SolidColorBrush> solid(D2D1_COLOR_F c) {
        ComPtr<ID2D1SolidColorBrush> b;
        check_hr(rt_->CreateSolidColorBrush(c, &b), "CreateSolidColorBrush");
        return b;
    }

    ComPtr<ID2D1LinearGradientBrush> linear_grad(
        float x0, float y0, float x1, float y1, D2D1_COLOR_F c0, D2D1_COLOR_F c1) {
        D2D1_GRADIENT_STOP stops[2] = {{0.0f, c0}, {1.0f, c1}};
        ComPtr<ID2D1GradientStopCollection> col;
        check_hr(rt_->CreateGradientStopCollection(stops, 2, &col), "CreateGradientStopCollection");
        ComPtr<ID2D1LinearGradientBrush> b;
        check_hr(
            rt_->CreateLinearGradientBrush(
                D2D1::LinearGradientBrushProperties(D2D1::Point2F(x0, y0), D2D1::Point2F(x1, y1)),
                col.Get(), &b),
            "CreateLinearGradientBrush");
        return b;
    }

    ComPtr<IDWriteTextFormat> make_format(
        const wchar_t* family, float size, DWRITE_FONT_WEIGHT weight = DWRITE_FONT_WEIGHT_NORMAL,
        DWRITE_TEXT_ALIGNMENT align = DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT valign = DWRITE_PARAGRAPH_ALIGNMENT_NEAR) {
        ComPtr<IDWriteTextFormat> fmt;
        check_hr(
            eng_.dwrite()->CreateTextFormat(
                family, nullptr, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, L"en-US", &fmt),
            "CreateTextFormat");
        fmt->SetTextAlignment(align);
        fmt->SetParagraphAlignment(valign);
        return fmt;
    }

    D2D1_SIZE_F measure_text(
        const std::wstring& text, const wchar_t* family, float size,
        DWRITE_FONT_WEIGHT weight = DWRITE_FONT_WEIGHT_NORMAL, float max_w = 4000.0f) {
        auto fmt = make_format(family, size, weight);
        ComPtr<IDWriteTextLayout> layout;
        check_hr(
            eng_.dwrite()->CreateTextLayout(text.c_str(), static_cast<UINT32>(text.size()), fmt.Get(), max_w, 2000.0f, &layout),
            "CreateTextLayout");
        DWRITE_TEXT_METRICS m{};
        check_hr(layout->GetMetrics(&m), "GetMetrics");
        return D2D1::SizeF(m.widthIncludingTrailingWhitespace, m.height);
    }

    void draw_text(
        const std::wstring& text, float x, float y, float w, float h,
        const wchar_t* family, float size, DWRITE_FONT_WEIGHT weight, D2D1_COLOR_F color,
        DWRITE_TEXT_ALIGNMENT align = DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT valign = DWRITE_PARAGRAPH_ALIGNMENT_NEAR) {
        auto fmt = make_format(family, size, weight, align, valign);
        auto br = solid(color);
        rt_->DrawText(text.c_str(), static_cast<UINT32>(text.size()), fmt.Get(), D2D1::RectF(x, y, x + w, y + h), br.Get());
    }

    void fill_rect(float x, float y, float w, float h, ID2D1Brush* br) {
        rt_->FillRectangle(D2D1::RectF(x, y, x + w, y + h), br);
    }

    void fill_rrect(float x, float y, float w, float h, float r, ID2D1Brush* br) {
        rt_->FillRoundedRectangle(D2D1::RoundedRect(D2D1::RectF(x, y, x + w, y + h), r, r), br);
    }

    void draw_rrect(float x, float y, float w, float h, float r, D2D1_COLOR_F color, float stroke = 1.5f) {
        auto br = solid(color);
        rt_->DrawRoundedRectangle(D2D1::RoundedRect(D2D1::RectF(x, y, x + w, y + h), r, r), br.Get(), stroke);
    }

    void fill_radial_glow(float cx, float cy, float rx, float ry, uint32_t hex, float alpha) {
        D2D1_GRADIENT_STOP stops[3] = {
            {0.0f, rgba(hex, alpha)},
            {0.55f, rgba(hex, alpha * 0.30f)},
            {1.0f, rgba(hex, 0.0f)},
        };
        ComPtr<ID2D1GradientStopCollection> col;
        check_hr(rt_->CreateGradientStopCollection(stops, 3, &col), "CreateGradientStopCollection");
        ComPtr<ID2D1RadialGradientBrush> br;
        check_hr(
            rt_->CreateRadialGradientBrush(
                D2D1::RadialGradientBrushProperties(D2D1::Point2F(cx, cy), D2D1::Point2F(0, 0), rx, ry),
                col.Get(), &br),
            "CreateRadialGradientBrush");
        rt_->FillEllipse(D2D1::Ellipse(D2D1::Point2F(cx, cy), rx, ry), br.Get());
    }

    void draw_backdrop(const Theme& t, bool rounded_outer = true) {
        ComPtr<ID2D1RoundedRectangleGeometry> clip_geo;
        if (rounded_outer) {
            check_hr(
                eng_.d2d()->CreateRoundedRectangleGeometry(
                    D2D1::RoundedRect(D2D1::RectF(0, 0, w_, h_), 28.0f, 28.0f), &clip_geo),
                "CreateRoundedRectangleGeometry");
            rt_->PushLayer(D2D1::LayerParameters(D2D1::InfiniteRect(), clip_geo.Get()), nullptr);
        }

        auto bg = linear_grad(0, 0, w_, h_, rgba(t.bg0), rgba(t.bg1));
        fill_rect(0, 0, w_, h_, bg.Get());

        // Subtle dot matrix grid
        auto dot_br = solid(rgba(t.dark ? 0x94A3B8 : 0x64748B, t.dot_alpha));
        float step = 32.0f;
        for (float y = 28.0f; y < h_ - 20.0f; y += step) {
            for (float x = 28.0f; x < w_ - 20.0f; x += step) {
                rt_->FillEllipse(D2D1::Ellipse(D2D1::Point2F(x, y), 1.25f, 1.25f), dot_br.Get());
            }
        }
        // Ambient radial studio lights (cleanly clipped inside rounded outer frame)
        fill_radial_glow(w_ * 0.14f, h_ * 0.16f, w_ * 0.42f, h_ * 0.65f, t.bar_v1_0, t.dark ? 0.15f : 0.06f);
        fill_radial_glow(w_ * 0.88f, h_ * 0.22f, w_ * 0.38f, h_ * 0.60f, t.accent_cyan, t.dark ? 0.13f : 0.05f);
        fill_radial_glow(w_ * 0.55f, h_ * 0.95f, w_ * 0.40f, h_ * 0.45f, t.accent_violet, t.dark ? 0.08f : 0.03f);

        if (rounded_outer) {
            rt_->PopLayer();
            draw_rrect(1.0f, 1.0f, w_ - 2.0f, h_ - 2.0f, 27.0f, rgba(t.border_strong, t.dark ? 0.78f : 0.95f), 2.0f);
        }
    }

    void draw_card(float x, float y, float w, float h, float r, const Theme& t, uint32_t top_accent = 0) {
        for (int i = 4; i >= 1; --i) {
            float e = static_cast<float>(i) * 3.0f;
            float a = t.shadow_alpha * (0.35f / static_cast<float>(i));
            auto sbr = solid(rgba(0x000000, a));
            fill_rrect(x - e * 0.3f, y + e * 0.7f, w + e * 0.6f, h + e * 0.6f, r + e * 0.4f, sbr.Get());
        }
        auto fill = linear_grad(x, y, x, y + h, rgba(t.card0, t.dark ? 0.97f : 1.0f), rgba(t.card1, t.dark ? 0.97f : 1.0f));
        fill_rrect(x, y, w, h, r, fill.Get());
        draw_rrect(x, y, w, h, r, rgba(t.border, t.dark ? 0.95f : 1.0f), 1.5f);
        if (top_accent != 0) {
            auto abr = solid(rgba(top_accent, 0.95f));
            fill_rrect(x + 20.0f, y + 1.5f, w - 40.0f, 4.0f, 2.0f, abr.Get());
        }
    }

    float pill_width(
        const std::wstring& text, const wchar_t* family, float font_size,
        DWRITE_FONT_WEIGHT weight, float pad_x = 16.0f) {
        auto sz = measure_text(text, family, font_size, weight);
        return std::ceil(sz.width) + pad_x * 2.0f;
    }

    float draw_pill(
        float x, float y, const std::wstring& text, const wchar_t* family, float font_size,
        DWRITE_FONT_WEIGHT weight, D2D1_COLOR_F bg, D2D1_COLOR_F border, D2D1_COLOR_F fg,
        float pad_x = 16.0f, float pad_y = 7.0f) {
        auto sz = measure_text(text, family, font_size, weight);
        float pw = std::ceil(sz.width) + pad_x * 2.0f;
        float ph = std::ceil(sz.height) + pad_y * 2.0f;
        float r = ph * 0.5f;
        auto b = solid(bg);
        fill_rrect(x, y, pw, ph, r, b.Get());
        draw_rrect(x, y, pw, ph, r, border, 1.35f);
        draw_text(text, x, y, pw, ph, family, font_size, weight, fg,
                  DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        return pw;
    }

    float draw_pill_right(
        float right_x, float y, const std::wstring& text, const wchar_t* family, float font_size,
        DWRITE_FONT_WEIGHT weight, D2D1_COLOR_F bg, D2D1_COLOR_F border, D2D1_COLOR_F fg,
        float pad_x = 18.0f, float pad_y = 8.0f) {
        float pw = pill_width(text, family, font_size, weight, pad_x);
        return draw_pill(right_x - pw, y, text, family, font_size, weight, bg, border, fg, pad_x, pad_y);
    }

    float draw_pill_centered(
        float center_x, float y, const std::wstring& text, const wchar_t* family, float font_size,
        DWRITE_FONT_WEIGHT weight, D2D1_COLOR_F bg, D2D1_COLOR_F border, D2D1_COLOR_F fg,
        float pad_x = 16.0f, float pad_y = 6.0f) {
        float pw = pill_width(text, family, font_size, weight, pad_x);
        return draw_pill(center_x - pw * 0.5f, y, text, family, font_size, weight, bg, border, fg, pad_x, pad_y);
    }

    void draw_bezier_arrow(float x1, float y1, float x2, float y2, D2D1_COLOR_F color, float stroke = 2.6f) {
        ComPtr<ID2D1PathGeometry> path;
        check_hr(eng_.d2d()->CreatePathGeometry(&path), "CreatePathGeometry");
        ComPtr<ID2D1GeometrySink> sink;
        check_hr(path->Open(&sink), "Open");
        float dx = (x2 - x1) * 0.48f;
        sink->BeginFigure(D2D1::Point2F(x1, y1), D2D1_FIGURE_BEGIN_HOLLOW);
        sink->AddBezier(D2D1::BezierSegment(
            D2D1::Point2F(x1 + dx, y1),
            D2D1::Point2F(x2 - dx, y2),
            D2D1::Point2F(x2 - 8.0f, y2)));
        sink->EndFigure(D2D1_FIGURE_END_OPEN);
        check_hr(sink->Close(), "Close");

        auto br = solid(color);
        rt_->DrawGeometry(path.Get(), br.Get(), stroke, eng_.round_stroke());

        ComPtr<ID2D1PathGeometry> head;
        check_hr(eng_.d2d()->CreatePathGeometry(&head), "CreatePathGeometry(head)");
        ComPtr<ID2D1GeometrySink> hsink;
        check_hr(head->Open(&hsink), "Open(head)");
        hsink->BeginFigure(D2D1::Point2F(x2, y2), D2D1_FIGURE_BEGIN_FILLED);
        hsink->AddLine(D2D1::Point2F(x2 - 12.0f, y2 - 6.5f));
        hsink->AddLine(D2D1::Point2F(x2 - 9.0f, y2));
        hsink->AddLine(D2D1::Point2F(x2 - 12.0f, y2 + 6.5f));
        hsink->EndFigure(D2D1_FIGURE_END_CLOSED);
        check_hr(hsink->Close(), "Close(head)");
        rt_->FillGeometry(head.Get(), br.Get());
    }

    // Unified geometric Phone Harness emblem: rounded device silhouette + SoM reticles + rounded TCP pulse arcs.
    void draw_phone_mark(float cx, float cy, float size) {
        float s = size / 100.0f;
        fill_radial_glow(cx - 8.0f * s, cy + 10.0f * s, 42.0f * s, 42.0f * s, 0xFF6B35, 0.28f);
        fill_radial_glow(cx + 14.0f * s, cy - 14.0f * s, 38.0f * s, 38.0f * s, 0x00D4FF, 0.26f);

        // Tight, round-capped TCP signal arcs on top-right
        for (int i = 0; i < 3; ++i) {
            float rad = (13.5f + i * 7.2f) * s;
            float ax = cx + 17.5f * s;
            float ay = cy - 26.5f * s;
            ComPtr<ID2D1PathGeometry> arc;
            check_hr(eng_.d2d()->CreatePathGeometry(&arc), "CreatePathGeometry(arc)");
            ComPtr<ID2D1GeometrySink> sink;
            check_hr(arc->Open(&sink), "Open(arc)");
            float a0 = -kPi * 0.43f;
            float a1 = -kPi * 0.05f;
            sink->BeginFigure(D2D1::Point2F(ax + std::cos(a0) * rad, ay + std::sin(a0) * rad), D2D1_FIGURE_BEGIN_HOLLOW);
            sink->AddArc(D2D1::ArcSegment(
                D2D1::Point2F(ax + std::cos(a1) * rad, ay + std::sin(a1) * rad),
                D2D1::SizeF(rad, rad), 0.0f, D2D1_SWEEP_DIRECTION_CLOCKWISE, D2D1_ARC_SIZE_SMALL));
            sink->EndFigure(D2D1_FIGURE_END_OPEN);
            check_hr(sink->Close(), "Close(arc)");
            auto abr = solid(rgba(0x00D4FF, 0.90f - i * 0.24f));
            rt_->DrawGeometry(arc.Get(), abr.Get(), 2.9f * s, eng_.round_stroke());
        }

        // Phone outer body
        float pw = 46.0f * s;
        float ph = 78.0f * s;
        float px = cx - pw * 0.5f;
        float py = cy - ph * 0.5f;
        auto body_bg = linear_grad(px, py, px + pw, py + ph, rgba(0x1E293B), rgba(0x0F172A));
        fill_rrect(px, py, pw, ph, 10.0f * s, body_bg.Get());
        auto rim = linear_grad(px, py, px + pw, py + ph, rgba(0x00D4FF, 0.88f), rgba(0xFF6B35, 0.88f));
        rt_->DrawRoundedRectangle(D2D1::RoundedRect(D2D1::RectF(px, py, px + pw, py + ph), 10.0f * s, 10.0f * s), rim.Get(), 2.4f * s);

        // Inner viewport screen
        float sx = px + 4.5f * s;
        float sy = py + 8.0f * s;
        float sw = pw - 9.0f * s;
        float sh = ph - 16.0f * s;
        auto scr = linear_grad(sx, sy, sx, sy + sh, rgba(0x09101E), rgba(0x111C33));
        fill_rrect(sx, sy, sw, sh, 5.5f * s, scr.Get());

        // Speaker notch
        auto notch = solid(rgba(0x475569));
        fill_rrect(cx - 7.0f * s, py + 3.2f * s, 14.0f * s, 2.2f * s, 1.1f * s, notch.Get());

        // Top mini UI header bar
        auto bar_muted = solid(rgba(0x334155, 0.88f));
        fill_rrect(sx + 4.5f * s, sy + 5.5f * s, sw - 9.0f * s, 6.0f * s, 2.5f * s, bar_muted.Get());

        // Highlighted SoM interactive box #1 (ember)
        float bx = sx + 4.5f * s;
        float by = sy + 17.5f * s;
        float bw = sw - 9.0f * s;
        float bh = 16.5f * s;
        fill_rrect(bx, by, bw, bh, 3.2f * s, solid(rgba(0xFF6B35, 0.22f)).Get());
        draw_rrect(bx, by, bw, bh, 3.2f * s, rgba(0xFF6B35, 0.98f), 2.0f * s);
        fill_rrect(bx, by - 5.0f * s, 11.0f * s, 8.0f * s, 2.2f * s, solid(rgba(0xFF6B35)).Get());
        if (size >= 70.0f) {
            draw_text(L"1", bx, by - 5.4f * s, 11.0f * s, 8.6f * s, L"Cascadia Mono", 6.0f * s,
                      DWRITE_FONT_WEIGHT_BOLD, rgba(0x090D16), DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        }

        // Secondary SoM box #2 (cyan) with matching [2] badge
        float b2y = by + 22.0f * s;
        float b2h = 13.5f * s;
        fill_rrect(bx, b2y, bw * 0.68f, b2h, 3.0f * s, solid(rgba(0x00D4FF, 0.18f)).Get());
        draw_rrect(bx, b2y, bw * 0.68f, b2h, 3.0f * s, rgba(0x00D4FF, 0.96f), 1.8f * s);
        fill_rrect(bx, b2y - 4.8f * s, 10.5f * s, 7.6f * s, 2.2f * s, solid(rgba(0x00D4FF)).Get());
        if (size >= 70.0f) {
            draw_text(L"2", bx, b2y - 5.2f * s, 10.5f * s, 8.2f * s, L"Cascadia Mono", 5.8f * s,
                      DWRITE_FONT_WEIGHT_BOLD, rgba(0x090D16), DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        }

        // Bottom subtle emerald telemetry bar inside viewport (fills bottom nicely)
        fill_rrect(bx, sy + sh - 7.5f * s, bw, 4.0f * s, 2.0f * s, solid(rgba(0x10B981, 0.72f)).Get());

        // Home gesture pill
        fill_rrect(cx - 8.0f * s, py + ph - 5.0f * s, 16.0f * s, 2.0f * s, 1.0f * s, solid(rgba(0x64748B, 0.85f)).Get());
    }

    void save_png(const std::wstring& path) {
        check_hr(rt_->EndDraw(), "EndDraw");
        ComPtr<IWICStream> stream;
        check_hr(eng_.wic()->CreateStream(&stream), "CreateStream");
        check_hr(stream->InitializeFromFilename(path.c_str(), GENERIC_WRITE), "InitializeFromFilename");

        ComPtr<IWICBitmapEncoder> enc;
        check_hr(eng_.wic()->CreateEncoder(GUID_ContainerFormatPng, nullptr, &enc), "CreateEncoder");
        check_hr(enc->Initialize(stream.Get(), WICBitmapEncoderNoCache), "Encoder::Initialize");

        ComPtr<IWICBitmapFrameEncode> frame;
        check_hr(enc->CreateNewFrame(&frame, nullptr), "CreateNewFrame");
        check_hr(frame->Initialize(nullptr), "Frame::Initialize");
        check_hr(frame->SetSize(static_cast<UINT>(w_), static_cast<UINT>(h_)), "SetSize");
        WICPixelFormatGUID fmt = GUID_WICPixelFormat32bppBGRA;
        check_hr(frame->SetPixelFormat(&fmt), "SetPixelFormat");
        check_hr(frame->WriteSource(bitmap_.Get(), nullptr), "WriteSource");
        check_hr(frame->Commit(), "Frame::Commit");
        check_hr(enc->Commit(), "Encoder::Commit");
    }

private:
    GraphicsEngine& eng_;
    float w_;
    float h_;
    ComPtr<IWICBitmap> bitmap_;
    ComPtr<ID2D1RenderTarget> rt_;
};

// -----------------------------------------------------------------------------
// 1. App Icon / Logo (512x512 PNG — strictly clipped inside squircle)
// -----------------------------------------------------------------------------
void render_logo(GraphicsEngine& eng, const std::wstring& out_path) {
    Canvas c(eng, 512, 512);
    float pad = 24.0f;
    float sz = 512.0f - pad * 2.0f;

    ComPtr<ID2D1RoundedRectangleGeometry> clip_geo;
    check_hr(
        eng.d2d()->CreateRoundedRectangleGeometry(
            D2D1::RoundedRect(D2D1::RectF(pad, pad, pad + sz, pad + sz), 108.0f, 108.0f), &clip_geo),
        "CreateRoundedRectangleGeometry(logo)");

    c.rt()->PushLayer(D2D1::LayerParameters(D2D1::InfiniteRect(), clip_geo.Get()), nullptr);
    auto bg = c.linear_grad(pad, pad, pad + sz, pad + sz, rgba(0x090F1E), rgba(0x13203A));
    c.fill_rect(pad, pad, sz, sz, bg.Get());
    c.fill_radial_glow(130.0f, 385.0f, 200.0f, 200.0f, 0xFF6B35, 0.24f);
    c.fill_radial_glow(385.0f, 130.0f, 200.0f, 200.0f, 0x00D4FF, 0.22f);
    c.draw_phone_mark(244.0f, 260.0f, 326.0f);
    c.rt()->PopLayer();

    // Metallic gradient rim drawn cleanly AFTER clip layer
    auto rim = c.linear_grad(pad, pad, pad + sz, pad + sz, rgba(0x00D4FF, 0.72f), rgba(0xFF6B35, 0.80f));
    c.rt()->DrawRoundedRectangle(
        D2D1::RoundedRect(D2D1::RectF(pad + 2, pad + 2, pad + sz - 2, pad + sz - 2), 106.0f, 106.0f), rim.Get(), 4.0f);

    c.save_png(out_path);
}

// -----------------------------------------------------------------------------
// 2. Hero Banner (2400x800 PNG)
// -----------------------------------------------------------------------------
void render_banner(GraphicsEngine& eng, const std::wstring& out_path) {
    const Theme t = dark_theme();
    Canvas c(eng, 2400, 800);
    c.draw_backdrop(t, true);

    auto top_grad = c.linear_grad(80, 0, 2320, 0, rgba(t.bar_v1_0, 0.92f), rgba(t.accent_cyan, 0.92f));
    c.fill_rrect(96.0f, 2.0f, 2208.0f, 4.0f, 2.0f, top_grad.Get());

    // Left column: emblem + version/stack pills
    c.draw_phone_mark(134.0f, 114.0f, 84.0f);
    float px = 216.0f;
    float py = 92.0f;
    px += c.draw_pill(px, py, L"v1.0.0 RELEASE", L"Cascadia Mono", 18.0f, DWRITE_FONT_WEIGHT_BOLD,
                      rgba(t.bar_v1_0, 0.20f), rgba(t.bar_v1_0, 0.88f), rgba(0xFFB48F)) + 14.0f;
    px += c.draw_pill(px, py, L"RUST 2024", L"Cascadia Mono", 18.0f, DWRITE_FONT_WEIGHT_SEMI_BOLD,
                      rgba(t.accent_cyan, 0.16f), rgba(t.accent_cyan, 0.75f), rgba(0x7CEBFF)) + 14.0f;
    px += c.draw_pill(px, py, L"MCP rmcp 3.12", L"Cascadia Mono", 18.0f, DWRITE_FONT_WEIGHT_SEMI_BOLD,
                      rgba(t.accent_violet, 0.17f), rgba(t.accent_violet, 0.75f), rgba(0xE2C4FF)) + 14.0f;
    c.draw_pill(px, py, L"ZERO PYTHON", L"Cascadia Mono", 18.0f, DWRITE_FONT_WEIGHT_SEMI_BOLD,
                rgba(t.accent_emerald, 0.16f), rgba(t.accent_emerald, 0.75f), rgba(0x6EE7B7));

    // Display Title
    c.draw_text(L"PHONE HARNESS", 96.0f, 178.0f, 1240.0f, 122.0f, L"Bahnschrift", 104.0f,
                DWRITE_FONT_WEIGHT_BOLD, rgba(t.text_primary));
    auto rule = c.linear_grad(96, 304, 620, 304, rgba(t.bar_v1_0), rgba(t.accent_cyan, 0.0f));
    c.fill_rrect(96.0f, 302.0f, 520.0f, 5.0f, 2.5f, rule.Get());

    // Executive Subtitle (2 clean lines, zero orphan hyphen wrap)
    c.draw_text(
        L"An 89-tool native Rust MCP server for real Android devices.\n"
        L"Direct ADB TCP, persistent shell pools, 26.1x faster observe, and pure-Rust Set-of-Marks.",
        96.0f, 334.0f, 1250.0f, 108.0f, L"Segoe UI", 24.5f, DWRITE_FONT_WEIGHT_NORMAL, rgba(t.text_secondary));

    // 4 KPI Metric Cards
    struct Kpi { const wchar_t* val; const wchar_t* label; const wchar_t* sub; uint32_t accent; };
    const Kpi kpis[4] = {
        {L"89", L"MCP TOOLS", L"69 core + 20 new", t.accent_ember},
        {L"0.32 ms", L"ADB TCP PING", L"62.8x vs adb.exe", t.accent_cyan},
        {L"26.1x", L"FASTER OBSERVE", L"275 ms vs 7,186 ms", t.accent_emerald},
        {L"4.66 MiB", L"SINGLE BINARY", L"0 CLI fallbacks", t.accent_violet},
    };
    float kx = 96.0f;
    float ky = 482.0f;
    float kw = 286.0f;
    float kh = 186.0f;
    float kgap = 22.0f;
    for (int i = 0; i < 4; ++i) {
        c.draw_card(kx, ky, kw, kh, 18.0f, t, kpis[i].accent);
        c.draw_text(kpis[i].val, kx + 22.0f, ky + 26.0f, kw - 44.0f, 62.0f, L"Bahnschrift", 48.0f,
                    DWRITE_FONT_WEIGHT_BOLD, rgba(t.text_primary));
        c.draw_text(kpis[i].label, kx + 22.0f, ky + 96.0f, kw - 44.0f, 30.0f, L"Cascadia Mono", 16.5f,
                    DWRITE_FONT_WEIGHT_BOLD, rgba(kpis[i].accent));
        c.draw_text(kpis[i].sub, kx + 22.0f, ky + 132.0f, kw - 44.0f, 28.0f, L"Segoe UI", 18.0f,
                    DWRITE_FONT_WEIGHT_NORMAL, rgba(t.text_secondary));
        kx += kw + kgap;
    }

    // Bottom footer meta strip
    c.draw_text(
        L"github.com/ZachDreamZ/phone-harness-rust  \u00B7  MIT License  \u00B7  USB & Wi-Fi Android  \u00B7  No Root Required",
        96.0f, 718.0f, 1260.0f, 34.0f, L"Cascadia Mono", 16.5f, DWRITE_FONT_WEIGHT_NORMAL, rgba(t.text_muted));

    // Right column: Live Device + MCP Telemetry Preview Window
    float rx = 1388.0f;
    float ry = 74.0f;
    float rw = 924.0f;
    float rh = 656.0f;
    c.draw_card(rx, ry, rw, rh, 22.0f, t, 0);

    auto hdr_bg = c.solid(rgba(0x0B1222, 0.96f));
    c.fill_rrect(rx + 2, ry + 2, rw - 4, 52.0f, 20.0f, hdr_bg.Get());
    c.fill_rect(rx + 2, ry + 30.0f, rw - 4, 24.0f, hdr_bg.Get());
    c.fill_rect(rx + 2, ry + 54.0f, rw - 4, 1.5f, c.solid(rgba(t.border)).Get());
    c.rt()->FillEllipse(D2D1::Ellipse(D2D1::Point2F(rx + 28, ry + 28), 6.5f, 6.5f), c.solid(rgba(0xF43F5E, 0.88f)).Get());
    c.rt()->FillEllipse(D2D1::Ellipse(D2D1::Point2F(rx + 50, ry + 28), 6.5f, 6.5f), c.solid(rgba(0xF59E0B, 0.88f)).Get());
    c.rt()->FillEllipse(D2D1::Ellipse(D2D1::Point2F(rx + 72, ry + 28), 6.5f, 6.5f), c.solid(rgba(0x10B981, 0.88f)).Get());
    c.draw_text(L"mcp://phone_harness \u00B7 U4YYD22415503298 (JLN-LX1 \u00B7 Android 12)", rx + 96.0f, ry + 14.0f, rw - 120.0f, 30.0f,
                L"Cascadia Mono", 16.5f, DWRITE_FONT_WEIGHT_SEMI_BOLD, rgba(t.text_secondary));

    // Left preview sub-panel: Realistic Phone Wireframe with Set-of-Marks boxes
    float fx = rx + 36.0f;
    float fy = ry + 84.0f;
    float fw = 278.0f;
    float fh = 532.0f;
    auto phone_bg = c.linear_grad(fx, fy, fx + fw, fy + fh, rgba(0x162238), rgba(0x0B1120));
    c.fill_rrect(fx, fy, fw, fh, 34.0f, phone_bg.Get());
    c.draw_rrect(fx, fy, fw, fh, 34.0f, rgba(0x3B4F75), 2.5f);
    float sx = fx + 14.0f, sy = fy + 26.0f, sw = fw - 28.0f, sh = fh - 52.0f;
    c.fill_rrect(sx, sy, sw, sh, 20.0f, c.solid(rgba(0x080E1A)).Get());

    // Symmetric status bar margins (16px left & right)
    c.draw_text(L"16:37", sx + 16, sy + 10, 70, 22, L"Cascadia Mono", 13.0f, DWRITE_FONT_WEIGHT_BOLD, rgba(t.text_secondary));
    c.draw_text(L"5G \u00B7 93%", sx + sw - 96, sy + 10, 80, 22, L"Cascadia Mono", 13.0f, DWRITE_FONT_WEIGHT_SEMI_BOLD, rgba(t.accent_emerald), DWRITE_TEXT_ALIGNMENT_TRAILING);

    auto draw_som_box = [&](float bx, float by, float bw, float bh, const wchar_t* idx, const wchar_t* label, uint32_t col) {
        c.fill_rrect(bx, by, bw, bh, 10.0f, c.solid(rgba(col, 0.14f)).Get());
        c.draw_rrect(bx, by, bw, bh, 10.0f, rgba(col, 0.95f), 2.2f);
        c.fill_rrect(bx, by - 13.0f, 34.0f, 22.0f, 6.0f, c.solid(rgba(col)).Get());
        c.draw_text(idx, bx, by - 14.0f, 34.0f, 23.0f, L"Cascadia Mono", 13.0f, DWRITE_FONT_WEIGHT_BOLD,
                    rgba(0x070B14), DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        c.draw_text(label, bx + 14.0f, by + 5.0f, bw - 26.0f, bh - 6.0f, L"Segoe UI", 15.0f, DWRITE_FONT_WEIGHT_SEMI_BOLD,
                    rgba(t.text_primary), DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    };
    draw_som_box(sx + 16, sy + 56, sw - 32, 48, L"[1]", L"Search apps & settings", t.accent_cyan);
    c.fill_rrect(sx + 16, sy + 124, sw - 32, 112, 12.0f, c.solid(rgba(0x111C33)).Get());
    c.draw_text(L"View Hierarchy", sx + 30, sy + 138, sw - 60, 26, L"Segoe UI", 16.0f, DWRITE_FONT_WEIGHT_BOLD, rgba(t.text_primary));
    c.draw_text(L"446 active nodes parsed\nFNV-1a delta ready", sx + 30, sy + 168, sw - 60, 52, L"Segoe UI", 14.0f, DWRITE_FONT_WEIGHT_NORMAL, rgba(t.text_secondary));
    draw_som_box(sx + 16, sy + 260, sw - 32, 54, L"[2]", L"Continue", t.bar_v1_0);
    draw_som_box(sx + 16, sy + 344, (sw - 44) * 0.5f, 52, L"[3]", L"Details", t.accent_emerald);
    draw_som_box(sx + 28 + (sw - 44) * 0.5f, sy + 344, (sw - 44) * 0.5f, 52, L"[4]", L"Confirm", t.accent_violet);
    // Centered footer SoM telemetry pill inside phone screen
    c.draw_pill_centered(sx + sw * 0.5f, sy + sh - 46.0f, L"SoM 105 boxes \u00B7 540px", L"Cascadia Mono", 13.0f, DWRITE_FONT_WEIGHT_BOLD,
                         rgba(t.accent_cyan, 0.14f), rgba(t.accent_cyan, 0.58f), rgba(0x7CEBFF), 12.0f, 5.0f);

    // Right preview sub-panel: Live JSON-RPC & Transport Trace
    float tx = fx + fw + 30.0f;
    float ty = ry + 84.0f;
    float tw = rw - fw - 102.0f;
    float th = 532.0f;
    c.fill_rrect(tx, ty, tw, th, 16.0f, c.solid(rgba(0x070C17)).Get());
    c.draw_rrect(tx, ty, tw, th, 16.0f, rgba(t.border), 1.5f);

    struct TraceLine { const wchar_t* text; uint32_t color; DWRITE_FONT_WEIGHT weight; };
    const TraceLine lines[] = {
        {L"$ phone_observe(mode=\"auto\", diff_only=true)", t.accent_cyan, DWRITE_FONT_WEIGHT_BOLD},
        {L"  mode:          \"fast\" (view_hierarchy)", t.text_primary, DWRITE_FONT_WEIGHT_NORMAL},
        {L"  elements:      446 nodes  \u00B7  gen #14", t.text_primary, DWRITE_FONT_WEIGHT_NORMAL},
        {L"  latency_ms:    275.2 ms   (26.1x vs UIA)", t.accent_emerald, DWRITE_FONT_WEIGHT_SEMI_BOLD},
        {L"  transport:     \"adb_tcp_persistent\"", t.text_secondary, DWRITE_FONT_WEIGHT_NORMAL},
        {L"  cli_fallbacks: 0          (104 spawns avoided)", t.accent_amber, DWRITE_FONT_WEIGHT_SEMI_BOLD},
        {L"", t.text_muted, DWRITE_FONT_WEIGHT_NORMAL},
        {L"$ phone_act_and_observe(tap=2, gen=14)", t.accent_ember, DWRITE_FONT_WEIGHT_BOLD},
        {L"  status:        \"success\"", t.accent_emerald, DWRITE_FONT_WEIGHT_SEMI_BOLD},
        {L"  grounded:      [2] Button \"Continue\"", t.text_primary, DWRITE_FONT_WEIGHT_NORMAL},
        {L"  dom_diff:      +3 added, -1 removed, 0 stale", t.text_primary, DWRITE_FONT_WEIGHT_NORMAL},
        {L"", t.text_muted, DWRITE_FONT_WEIGHT_NORMAL},
        {L"$ phone_screenshot(max_width=540, som=true)", t.accent_violet, DWRITE_FONT_WEIGHT_BOLD},
        {L"  png_bytes:     413 KB     (-64.5% vs raw)", t.accent_emerald, DWRITE_FONT_WEIGHT_SEMI_BOLD},
        {L"  som_boxes:     105 labeled targets", t.text_primary, DWRITE_FONT_WEIGHT_NORMAL},
        {L"  security:      \"CONTENT_VISIBLE\"", t.text_secondary, DWRITE_FONT_WEIGHT_NORMAL},
    };
    float ly = ty + 24.0f;
    for (const auto& l : lines) {
        if (l.text[0] != L'\0') {
            c.draw_text(l.text, tx + 22.0f, ly, tw - 44.0f, 28.0f, L"Cascadia Mono", 16.5f, l.weight, rgba(l.color));
        }
        ly += 30.0f;
    }

    c.save_png(out_path);
}

// -----------------------------------------------------------------------------
// 3. Benchmarks Card — Dark & Light (1800x920 PNG)
// -----------------------------------------------------------------------------
void render_benchmarks(GraphicsEngine& eng, const Theme& t, const std::wstring& out_path) {
    Canvas c(eng, 1800, 920);
    c.draw_backdrop(t, true);

    // Header (pill dynamically flush-right to card edge 1736px)
    c.draw_text(L"Measured Performance Benchmarks", 68.0f, 50.0f, 1080.0f, 58.0f,
                L"Bahnschrift", 46.0f, DWRITE_FONT_WEIGHT_BOLD, rgba(t.text_primary));
    c.draw_pill_right(1736.0f, 56.0f, L"Huawei JLN-LX1 \u00B7 Android 12 \u00B7 USB", L"Cascadia Mono", 17.5f,
                      DWRITE_FONT_WEIGHT_SEMI_BOLD, rgba(t.accent_cyan, t.dark ? 0.14f : 0.10f),
                      rgba(t.accent_cyan, 0.72f), rgba(t.accent_cyan), 18.0f, 8.0f);
    c.draw_text(L"Real 5-run median latencies & payload sizes \u2014 Phone Harness v1.0.0 (native ADB TCP) vs legacy adb.exe / uiautomator",
                68.0f, 114.0f, 1660.0f, 34.0f, L"Segoe UI", 20.5f, DWRITE_FONT_WEIGHT_NORMAL, rgba(t.text_secondary));

    // Legend row
    float leg_y = 166.0f;
    auto ember_g = c.linear_grad(68, leg_y, 104, leg_y, rgba(t.bar_v1_0), rgba(t.bar_v1_1));
    c.fill_rrect(68.0f, leg_y + 4.0f, 34.0f, 16.0f, 5.0f, ember_g.Get());
    c.draw_text(L"Phone Harness v1.0.0 (native TCP / view hierarchy / resized PNG)", 114.0f, leg_y - 2.0f, 680.0f, 28.0f,
                L"Segoe UI", 17.5f, DWRITE_FONT_WEIGHT_SEMI_BOLD, rgba(t.text_primary));
    c.fill_rrect(808.0f, leg_y + 4.0f, 34.0f, 16.0f, 5.0f, c.solid(rgba(t.legacy_bar0)).Get());
    c.draw_text(L"Legacy Baseline (adb.exe CLI spawn / uiautomator / raw PNG)", 854.0f, leg_y - 2.0f, 640.0f, 28.0f,
                L"Segoe UI", 17.5f, DWRITE_FONT_WEIGHT_NORMAL, rgba(t.text_secondary));

    struct BenchRow {
        const wchar_t* title;
        const wchar_t* sub;
        double v1_val;
        double leg_val;
        const wchar_t* v1_lbl;
        const wchar_t* leg_lbl;
        const wchar_t* badge;
        uint32_t badge_col;
    };
    const BenchRow rows[5] = {
        {L"Device Discovery", L"host:devices-l vs adb.exe devices -l", 0.32, 20.10, L"0.32 ms", L"20.10 ms", L"62.8x faster", t.accent_cyan},
        {L"Screen Observe", L"446 live nodes (view hierarchy vs UIA)", 275.19, 7185.88, L"275.2 ms", L"7,185.9 ms", L"26.1x faster", t.accent_emerald},
        {L"Remote File Stat", L"native sync:STAT vs adb.exe shell stat", 16.48, 78.33, L"16.5 ms", L"78.3 ms", L"4.8x faster", t.accent_amber},
        {L"Shell Round-Trip", L"pooled exec:sh vs adb.exe shell echo", 26.63, 63.72, L"26.6 ms", L"63.7 ms", L"2.4x faster", t.accent_ember},
        {L"Screenshot Payload", L"max_width: 540 vs 1080x2388 raw PNG", 413.1, 1163.5, L"413 KB", L"1,164 KB", L"64.5% smaller", t.accent_violet},
    };

    float y = 216.0f;
    float row_h = 112.0f;
    float gap = 14.0f;
    float track_x = 468.0f;
    float track_w = 870.0f;

    for (int i = 0; i < 5; ++i) {
        const auto& r = rows[i];
        c.draw_card(64.0f, y, 1672.0f, row_h, 16.0f, t, 0);

        c.draw_text(r.title, 90.0f, y + 22.0f, 360.0f, 34.0f, L"Segoe UI", 23.0f, DWRITE_FONT_WEIGHT_BOLD, rgba(t.text_primary));
        c.draw_text(r.sub, 90.0f, y + 58.0f, 360.0f, 30.0f, L"Cascadia Mono", 14.5f, DWRITE_FONT_WEIGHT_NORMAL, rgba(t.text_muted));

        float leg_w = track_w;
        float v1_ratio = static_cast<float>(r.v1_val / r.leg_val);
        float v1_w = std::max(14.0f, track_w * v1_ratio);

        float bar1_y = y + 22.0f;
        float bar2_y = y + 60.0f;
        float bar_h = 28.0f;

        auto trk = c.solid(rgba(t.track_bg, t.dark ? 0.90f : 0.85f));
        c.fill_rrect(track_x, bar1_y, track_w, bar_h, 8.0f, trk.Get());
        c.fill_rrect(track_x, bar2_y, track_w, bar_h, 8.0f, trk.Get());

        auto v1_br = c.linear_grad(track_x, bar1_y, track_x + std::max(v1_w, 120.0f), bar1_y,
                                   rgba(t.bar_v1_0), rgba(t.bar_v1_1));
        c.fill_rrect(track_x, bar1_y, v1_w, bar_h, 8.0f, v1_br.Get());
        c.draw_text(r.v1_lbl, track_x + v1_w + 14.0f, bar1_y - 1.0f, 160.0f, bar_h + 2.0f,
                    L"Cascadia Mono", 18.0f, DWRITE_FONT_WEIGHT_BOLD, rgba(t.dark ? 0xFFB08A : 0xC2410C),
                    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_PARAGRAPH_ALIGNMENT_CENTER);

        auto leg_br = c.linear_grad(track_x, bar2_y, track_x + leg_w, bar2_y, rgba(t.legacy_bar0), rgba(t.legacy_bar1));
        c.fill_rrect(track_x, bar2_y, leg_w, bar_h, 8.0f, leg_br.Get());
        c.draw_text(r.leg_lbl, track_x + leg_w + 14.0f, bar2_y - 1.0f, 160.0f, bar_h + 2.0f,
                    L"Cascadia Mono", 17.5f, DWRITE_FONT_WEIGHT_SEMI_BOLD, rgba(t.text_secondary),
                    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_PARAGRAPH_ALIGNMENT_CENTER);

        // Accessible WCAG AA speedup badge pill (both dark & light themes use contrast-tuned accents)
        float bx = 1528.0f;
        float bw = 182.0f;
        float bh = 46.0f;
        float by = y + (row_h - bh) * 0.5f;
        c.fill_rrect(bx, by, bw, bh, 23.0f, c.solid(rgba(r.badge_col, t.dark ? 0.16f : 0.11f)).Get());
        c.draw_rrect(bx, by, bw, bh, 23.0f, rgba(r.badge_col, t.dark ? 0.85f : 0.72f), 1.6f);
        c.draw_text(r.badge, bx, by, bw, bh, L"Cascadia Mono", 18.0f, DWRITE_FONT_WEIGHT_BOLD,
                    rgba(r.badge_col), DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_CENTER);

        y += row_h + gap;
    }

    // Uniform footer bar
    c.draw_text(
        L"Lower is better  \u00B7  Measured live on U4YYD22415503298 (phone_benchmark + local adb.exe)  \u00B7  0 CLI fallbacks  \u00B7  104 spawns avoided  \u00B7  60.6% cache hit",
        68.0f, 862.0f, 1664.0f, 30.0f, L"Cascadia Mono", 15.0f, DWRITE_FONT_WEIGHT_NORMAL, rgba(t.text_muted),
        DWRITE_TEXT_ALIGNMENT_CENTER);

    c.save_png(out_path);
}

// -----------------------------------------------------------------------------
// 4. Architecture Diagram — Dark & Light (1800x840 PNG)
// -----------------------------------------------------------------------------
void render_architecture(GraphicsEngine& eng, const Theme& t, const std::wstring& out_path) {
    Canvas c(eng, 1800, 840);
    c.draw_backdrop(t, true);

    c.draw_text(L"Modular Architecture", 68.0f, 48.0f, 860.0f, 56.0f,
                L"Bahnschrift", 46.0f, DWRITE_FONT_WEIGHT_BOLD, rgba(t.text_primary));
    c.draw_pill_right(1736.0f, 54.0f, L"Zero-Spawn Native ADB Pipeline", L"Cascadia Mono", 17.5f,
                      DWRITE_FONT_WEIGHT_SEMI_BOLD, rgba(t.accent_ember, t.dark ? 0.16f : 0.10f),
                      rgba(t.accent_ember, 0.78f), rgba(t.accent_ember), 18.0f, 8.0f);
    c.draw_text(L"Single 4.66 MiB stripped Rust 2024 binary \u2014 stdio MCP frontend, 5 zero-bloat modules, direct ADB daemon TCP",
                68.0f, 110.0f, 1660.0f, 32.0f, L"Segoe UI", 20.0f, DWRITE_FONT_WEIGHT_NORMAL, rgba(t.text_secondary));

    float col1_x = 64.0f, col1_w = 276.0f;
    float col2_x = 428.0f, col2_w = 574.0f;
    float col3_x = 1090.0f, col3_w = 310.0f;
    float col4_x = 1488.0f, col4_w = 248.0f;
    float top_y = 172.0f, col_h = 596.0f;

    // Column 1: MCP Clients
    c.draw_card(col1_x, top_y, col1_w, col_h, 20.0f, t, t.accent_cyan);
    c.draw_text(L"MCP CLIENTS", col1_x + 22, top_y + 24, col1_w - 44, 28, L"Cascadia Mono", 16.5f, DWRITE_FONT_WEIGHT_BOLD, rgba(t.accent_cyan));
    c.draw_text(L"JSON-RPC 2.0 / stdio", col1_x + 22, top_y + 52, col1_w - 44, 26, L"Segoe UI", 16.0f, DWRITE_FONT_WEIGHT_NORMAL, rgba(t.text_muted));
    const wchar_t* clients[5] = {L"OpenCode", L"Claude Code", L"Cursor", L"Codex CLI", L"Any MCP Client"};
    for (int i = 0; i < 5; ++i) {
        float cy = top_y + 104.0f + i * 79.0f;
        c.fill_rrect(col1_x + 20, cy, col1_w - 40, 58.0f, 12.0f, c.solid(rgba(t.card_inner)).Get());
        c.draw_rrect(col1_x + 20, cy, col1_w - 40, 58.0f, 12.0f, rgba(t.border), 1.3f);
        c.draw_text(clients[i], col1_x + 36, cy, col1_w - 72, 58.0f, L"Segoe UI", 19.0f,
                    DWRITE_FONT_WEIGHT_SEMI_BOLD, rgba(t.text_primary), DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    }
    c.draw_pill_centered(col1_x + col1_w * 0.5f, top_y + col_h - 60.0f, L"89 typed tools", L"Cascadia Mono", 15.0f, DWRITE_FONT_WEIGHT_BOLD,
                         rgba(t.accent_cyan, t.dark ? 0.14f : 0.10f), rgba(t.accent_cyan, 0.70f), rgba(t.accent_cyan), 16.0f, 6.0f);

    // Column 2: Phone Harness Engine (5 modules — clean single-line descriptions)
    c.draw_card(col2_x, top_y, col2_w, col_h, 20.0f, t, t.accent_ember);
    c.draw_text(L"PHONE HARNESS ENGINE (RUST 2024)", col2_x + 24, top_y + 24, col2_w - 48, 28, L"Cascadia Mono", 16.5f, DWRITE_FONT_WEIGHT_BOLD, rgba(t.accent_ember));
    c.draw_text(L"rmcp 3.12 \u00B7 tokio multi-thread \u00B7 generation-gated lock", col2_x + 24, top_y + 52, col2_w - 48, 26, L"Segoe UI", 16.0f, DWRITE_FONT_WEIGHT_NORMAL, rgba(t.text_muted));

    struct Mod { const wchar_t* file; const wchar_t* desc; uint32_t col; };
    const Mod mods[5] = {
        {L"src/main.rs", L"89 MCP tools \u00B7 gen lock gate \u00B7 video watch \u00B7 screen security", t.accent_ember},
        {L"src/adb.rs", L"TCP :5037 \u00B7 4x exec:sh pool \u00B7 shell,v2 \u00B7 sync: \u00B7 TTL cache", t.accent_cyan},
        {L"src/xml.rs", L"dumpsys view hierarchy \u00B7 FNV-1a diff \u00B7 uiautomator fallback", t.accent_emerald},
        {L"src/image.rs", L"Pure-Rust PNG codec \u00B7 bilinear resize \u00B7 SoM \u00B7 32x32 diff", t.accent_violet},
        {L"src/parsers.rs", L"45+ keys \u00B7 multiline content \u00B7 OTP/notifs \u00B7 fuzzy packages", t.accent_amber},
    };
    for (int i = 0; i < 5; ++i) {
        float my = top_y + 96.0f + i * 94.0f;
        c.fill_rrect(col2_x + 20, my, col2_w - 40, 80.0f, 14.0f, c.solid(rgba(t.card_inner)).Get());
        c.draw_rrect(col2_x + 20, my, col2_w - 40, 80.0f, 14.0f, rgba(t.border), 1.4f);
        c.fill_rrect(col2_x + 20, my + 12, 5.0f, 56.0f, 2.5f, c.solid(rgba(mods[i].col)).Get());
        c.draw_text(mods[i].file, col2_x + 38, my + 12, col2_w - 58, 26, L"Cascadia Mono", 17.5f, DWRITE_FONT_WEIGHT_BOLD, rgba(mods[i].col));
        c.draw_text(mods[i].desc, col2_x + 38, my + 44, col2_w - 58, 26, L"Segoe UI", 15.0f, DWRITE_FONT_WEIGHT_NORMAL, rgba(t.text_secondary));
    }

    // Column 3: Native ADB Transport
    c.draw_card(col3_x, top_y, col3_w, col_h, 20.0f, t, t.accent_emerald);
    c.draw_text(L"ADB TRANSPORT", col3_x + 22, top_y + 24, col3_w - 44, 28, L"Cascadia Mono", 16.5f, DWRITE_FONT_WEIGHT_BOLD, rgba(t.accent_emerald));
    c.draw_text(L"127.0.0.1:5037 wire protocol", col3_x + 22, top_y + 52, col3_w - 44, 26, L"Segoe UI", 16.0f, DWRITE_FONT_WEIGHT_NORMAL, rgba(t.text_muted));
    struct Channel { const wchar_t* name; const wchar_t* stat; uint32_t col; };
    const Channel chs[4] = {
        {L"Persistent Shell Pool", L"4x exec:sh \u00B7 26.6 ms med", t.accent_emerald},
        {L"Host & Shell v2 TCP", L"0.32 ms ping \u00B7 exit code", t.accent_cyan},
        {L"Native sync: Protocol", L"STAT/LIST/RECV/SEND 16.5 ms", t.accent_amber},
        {L"TTL Cache + CLI Guard", L"60.6% hit \u00B7 0 CLI fallbacks", t.accent_violet},
    };
    for (int i = 0; i < 4; ++i) {
        float cy = top_y + 102.0f + i * 116.0f;
        c.fill_rrect(col3_x + 18, cy, col3_w - 36, 96.0f, 14.0f, c.solid(rgba(t.card_inner)).Get());
        c.draw_rrect(col3_x + 18, cy, col3_w - 36, 96.0f, 14.0f, rgba(chs[i].col, 0.58f), 1.5f);
        c.draw_text(chs[i].name, col3_x + 30, cy + 16, col3_w - 60, 30, L"Segoe UI", 18.0f, DWRITE_FONT_WEIGHT_BOLD, rgba(t.text_primary));
        c.draw_text(chs[i].stat, col3_x + 30, cy + 52, col3_w - 58, 26, L"Cascadia Mono", 13.5f, DWRITE_FONT_WEIGHT_SEMI_BOLD, rgba(chs[i].col));
    }

    // Column 4: Android Devices
    c.draw_card(col4_x, top_y, col4_w, col_h, 20.0f, t, t.accent_violet);
    c.draw_text(L"ANDROID TARGETS", col4_x + 20, top_y + 24, col4_w - 40, 28, L"Cascadia Mono", 16.0f, DWRITE_FONT_WEIGHT_BOLD, rgba(t.accent_violet));
    c.draw_text(L"USB & Wireless ADB", col4_x + 20, top_y + 52, col4_w - 40, 26, L"Segoe UI", 16.0f, DWRITE_FONT_WEIGHT_NORMAL, rgba(t.text_muted));
    const wchar_t* targets[5] = {L"View Hierarchy", L"Screencap / PNG", L"Input & Gestures", L"Content Providers", L"FLAG_SECURE Meta"};
    for (int i = 0; i < 5; ++i) {
        float ty = top_y + 104.0f + i * 79.0f;
        c.fill_rrect(col4_x + 18, ty, col4_w - 36, 58.0f, 12.0f, c.solid(rgba(t.card_inner)).Get());
        c.draw_rrect(col4_x + 18, ty, col4_w - 36, 58.0f, 12.0f, rgba(t.border), 1.3f);
        c.draw_text(targets[i], col4_x + 30, ty, col4_w - 60, 58.0f, L"Segoe UI", 17.5f,
                    DWRITE_FONT_WEIGHT_SEMI_BOLD, rgba(t.text_primary), DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    }
    c.draw_pill_centered(col4_x + col4_w * 0.5f, top_y + col_h - 60.0f, L"Multi-device", L"Cascadia Mono", 15.0f, DWRITE_FONT_WEIGHT_BOLD,
                         rgba(t.accent_violet, t.dark ? 0.16f : 0.10f), rgba(t.accent_violet, 0.70f), rgba(t.accent_violet), 16.0f, 6.0f);

    // Clean level horizontal arrows aligned to card vertical rhythm
    D2D1_COLOR_F arr_c1 = rgba(t.accent_cyan, 0.88f);
    D2D1_COLOR_F arr_c2 = rgba(t.accent_ember, 0.88f);
    D2D1_COLOR_F arr_c3 = rgba(t.accent_emerald, 0.88f);
    c.draw_bezier_arrow(col1_x + col1_w + 4, top_y + 240, col2_x - 4, top_y + 240, arr_c1, 2.8f);
    c.draw_bezier_arrow(col1_x + col1_w + 4, top_y + 420, col2_x - 4, top_y + 420, arr_c1, 2.8f);

    for (float ay : {top_y + 150.0f, top_y + 266.0f, top_y + 382.0f, top_y + 498.0f}) {
        c.draw_bezier_arrow(col2_x + col2_w + 4, ay, col3_x - 4, ay, arr_c2, 2.6f);
        c.draw_bezier_arrow(col3_x + col3_w + 4, ay, col4_x - 4, ay, arr_c3, 2.6f);
    }

    c.draw_text(
        L"All device-mutating actions pass through a process-wide lock gate and validate observation_generation before execution.",
        68.0f, 790.0f, 1664.0f, 28.0f, L"Cascadia Mono", 15.5f, DWRITE_FONT_WEIGHT_NORMAL, rgba(t.text_muted),
        DWRITE_TEXT_ALIGNMENT_CENTER);

    c.save_png(out_path);
}

// -----------------------------------------------------------------------------
// 5. Capabilities Bento Grid (1800x780 PNG)
// -----------------------------------------------------------------------------
void render_capabilities(GraphicsEngine& eng, const std::wstring& out_path) {
    const Theme t = dark_theme();
    Canvas c(eng, 1800, 780);
    c.draw_backdrop(t, true);

    c.draw_text(L"v1.0.0 Capability Matrix", 68.0f, 48.0f, 860.0f, 56.0f,
                L"Bahnschrift", 46.0f, DWRITE_FONT_WEIGHT_BOLD, rgba(t.text_primary));
    c.draw_pill_right(1736.0f, 54.0f, L"89 Tools \u00B7 16 Categories \u00B7 100% Backward Compatible", L"Cascadia Mono", 17.0f,
                      DWRITE_FONT_WEIGHT_SEMI_BOLD, rgba(t.accent_emerald, 0.16f), rgba(t.accent_emerald, 0.78f), rgba(0x6EE7B7), 18.0f, 8.0f);
    c.draw_text(L"Everything an AI agent needs to observe, act, inspect, debug, and verify real Android apps \u2014 zero Python runtime",
                68.0f, 110.0f, 1660.0f, 32.0f, L"Segoe UI", 20.0f, DWRITE_FONT_WEIGHT_NORMAL, rgba(t.text_secondary));

    struct Cap {
        const wchar_t* tag;
        const wchar_t* title;
        const wchar_t* body;
        const wchar_t* tools;
        uint32_t accent;
    };
    const Cap caps[6] = {
        {L"01 \u00B7 OBSERVE & ACT", L"Fused Act + Observe Loop",
         L"Execute gestures and receive a fresh indexed DOM + structural diff in one MCP turn. Fast view-hierarchy parsing with automatic uiautomator fallback.",
         L"phone_act_and_observe \u00B7 phone_observe_fast \u00B7 phone_find_elements", t.accent_ember},
        {L"02 \u00B7 COMPUTER VISION", L"Pure-Rust Set-of-Marks & OCR",
         L"Zero-dependency PNG codec draws crisp numbered bounding pills, crops regions, resizes to max_width (-64.5% bytes), and supports local Tesseract OCR taps.",
         L"phone_screenshot \u00B7 phone_save_screenshot \u00B7 phone_tap_ocr", t.accent_cyan},
        {L"03 \u00B7 TRANSPORT ENGINE", L"Zero-Spawn ADB TCP & Pools",
         L"Direct 127.0.0.1:5037 wire protocol with 4 persistent exec:sh workers, parallel command batching, port forward/reverse, and live latency benchmarking.",
         L"phone_shell_batch \u00B7 phone_device_info \u00B7 phone_benchmark", t.accent_emerald},
        {L"04 \u00B7 FILES & DATA", L"Native sync: & Structured Providers",
         L"Binary ADB sync: STAT/LIST/RECV/SEND with zero shell quoting. Multiline-safe content provider queries plus notification OTP and currency extraction.",
         L"phone_file_ops \u00B7 phone_content_query \u00B7 phone_get_notifications", t.accent_amber},
        {L"05 \u00B7 SECURITY", L"Evidence-Bound Screen Security",
         L"6 deterministic states from dumpsys window/SurfaceFlinger metadata first and pixel stats second. Never fakes FLAG_SECURE; zero root, zero bypass.",
         L"phone_screen_security \u00B7 SECURE_CONFIRMED \u00B7 CONTENT_VISIBLE", t.accent_violet},
        {L"06 \u00B7 MEDIA & LIFECYCLE", L"Local Video Watch & App Control",
         L"Bounded local MP4 frame capture and analysis, fuzzy app resolution, detailed package inspection, media playback control, key combos, and broadcasts.",
         L"phone_watch \u00B7 phone_app_info \u00B7 phone_media_control", t.accent_rose},
    };

    float start_x = 64.0f;
    float start_y = 170.0f;
    float card_w = 538.0f;
    float card_h = 266.0f;
    float gx = 29.0f;
    float gy = 26.0f;

    for (int i = 0; i < 6; ++i) {
        int col = i % 3;
        int row = i / 3;
        float x = start_x + col * (card_w + gx);
        float y = start_y + row * (card_h + gy);
        const auto& cap = caps[i];
        c.draw_card(x, y, card_w, card_h, 18.0f, t, cap.accent);

        c.draw_text(cap.tag, x + 26, y + 24, card_w - 52, 24, L"Cascadia Mono", 14.5f, DWRITE_FONT_WEIGHT_BOLD, rgba(cap.accent));
        c.draw_text(cap.title, x + 26, y + 52, card_w - 52, 36, L"Segoe UI", 24.0f, DWRITE_FONT_WEIGHT_BOLD, rgba(t.text_primary));
        c.draw_text(cap.body, x + 26, y + 96, card_w - 52, 102, L"Segoe UI", 17.5f, DWRITE_FONT_WEIGHT_NORMAL, rgba(t.text_secondary));

        // Bottom monospace tool strip (guaranteed single-line across all 6 cards)
        c.fill_rrect(x + 18, y + card_h - 54, card_w - 36, 36.0f, 9.0f, c.solid(rgba(t.card_inner)).Get());
        c.draw_rrect(x + 18, y + card_h - 54, card_w - 36, 36.0f, 9.0f, rgba(cap.accent, 0.40f), 1.15f);
        c.draw_text(cap.tools, x + 26, y + card_h - 54, card_w - 52, 36.0f, L"Cascadia Mono", 11.8f,
                    DWRITE_FONT_WEIGHT_SEMI_BOLD, rgba(cap.accent), DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    }

    c.save_png(out_path);
}

} // namespace

int wmain(int argc, wchar_t** argv) {
    try {
        std::filesystem::path out_dir = (argc >= 2) ? std::filesystem::path(argv[1]) : std::filesystem::path(L"assets");
        std::filesystem::create_directories(out_dir);

        GraphicsEngine eng;
        const auto emit = [&](const wchar_t* name, auto&& fn) {
            auto p = (out_dir / name).wstring();
            fn(p);
            auto bytes = std::filesystem::file_size(out_dir / name);
            std::wprintf(L"GENERATED %-26ls (%llu bytes)\n", name, static_cast<unsigned long long>(bytes));
        };

        emit(L"logo.png", [&](const std::wstring& p) { render_logo(eng, p); });
        emit(L"banner.png", [&](const std::wstring& p) { render_banner(eng, p); });
        emit(L"benchmarks-dark.png", [&](const std::wstring& p) { render_benchmarks(eng, dark_theme(), p); });
        emit(L"benchmarks-light.png", [&](const std::wstring& p) { render_benchmarks(eng, light_theme(), p); });
        emit(L"architecture-dark.png", [&](const std::wstring& p) { render_architecture(eng, dark_theme(), p); });
        emit(L"architecture-light.png", [&](const std::wstring& p) { render_architecture(eng, light_theme(), p); });
        emit(L"capabilities.png", [&](const std::wstring& p) { render_capabilities(eng, p); });
        return 0;
    } catch (const std::exception& ex) {
        std::fprintf(stderr, "assetgen error: %s\n", ex.what());
        return 1;
    }
}
