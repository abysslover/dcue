# dcue

[English](../../README.md) | [简体中文](README.zh-CN.md) | [हिन्दी](README.hi.md) | [Español](README.es.md) | **العربية** | [Français](README.fr.md) | [Português](README.pt.md) | [Bahasa Indonesia](README.id.md) | [Русский](README.ru.md) | [Deutsch](README.de.md) | [日本語](README.ja.md) | [Tiếng Việt](README.vi.md) | [한국어](README.ko.md)

**أداة Data / Directory / Discipline CUE في ملف تنفيذي واحد نقي بـ Rust (~2 MiB).** شجرة مشاريع أصلية لسطح المكتب وفهرس محلي `<10ms` وطوبولوجيا ويب تفاعلية.

![عرض dcue](../../doc/assets/dcue-demo.gif)

## البدء السريع

نزّل `dcue-linux-x86_64` أو `dcue-windows-x86_64.exe` من [Releases](https://github.com/abysslover/dcue/releases) ثم نفّذ:

```sh
install -m 0755 dcue-linux-x86_64 ~/.local/bin/dcue
dcue setup --code-root ~/projects --attach-lico --apply
dcue
```

شغّل `dcue` لفتح نافذة سطح المكتب المستقلة (دون فتح منفذ)، أو `dcue -h` لأوامر الطرفية، أو `dcue --web` لعرض المتصفح.

## عرض شجرة المشاريع وطبقات التخزين

وسّع النطاقات والفئات والمجلدات الفعلية بالتحميل الكسول دون حد للعمق، مع أشرطة سعة Hot/Warm وفلاتر 10 أنواع وحماية `LOCK` للبيانات الوصفية فقط للمجلدات المقيدة.

![واجهة dcue الأصلية](../../doc/assets/dcue-gui.png)

## استكشاف العلاقات في المتصفح أو Lico

شغّل `dcue --web` لعرض روابط SVG التفاعلية بين مستودعات الشيفرة ومساحات Hot/Warm والمستودعات المرجعية والمكونات، أو اربط `dcue tree --json` مباشرة مع [Lico](https://github.com/abysslover/lico).

![واجهة الويب dcue](../../doc/assets/dcue-web.png)

## الاستخدام من الطرفية أو السكربتات

```sh
dcue find my-project   # بحث محلي في <10ms
dcue tree --json       # لقطة JSON للشجرة والتخزين والطوبولوجيا
dcue doctor            # فحص الجذور والبيانات والروابط الرمزية
dcue gc                # تنظيف آمن للذاكرة المؤقتة (dry-run افتراضيا)
dcue repo list         # فهرس المستودعات المرجعية المركزية
dcue comp check .      # فحص مكونات 3-split وإيصالات SHA-256
```

## المزيد

| أريد | القراءة |
|---|---|
| ضبط النطاقات والجذور و policy.toml | [الدليل / الإعداد](../../doc/guide.md#configuration) |
| عرض جميع الأوامر والاختصارات | [الدليل / الأوامر](../../doc/guide.md#commands-and-shortcuts) |
| ربط dcue مع Lico | [الدليل / تكامل Lico](../../doc/guide.md#lico-integration) |
| البناء من المصدر | [الدليل / البناء](../../doc/guide.md#build-from-source) |
| دعم المشروع | [GitHub Sponsors](https://github.com/sponsors/abysslover) |

ملف تنفيذي واحد 100% بـ Rust دون مكتبات GUI أو HTTP خارجية.

[MIT](../../LICENSE).
