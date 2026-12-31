# dcue

[English](../../README.md) | [简体中文](README.zh-CN.md) | **हिन्दी** | [Español](README.es.md) | [العربية](README.ar.md) | [Français](README.fr.md) | [Português](README.pt.md) | [Bahasa Indonesia](README.id.md) | [Русский](README.ru.md) | [Deutsch](README.de.md) | [日本語](README.ja.md) | [Tiếng Việt](README.vi.md) | [한국어](README.ko.md)

**~2 MiB प्योर Rust सिंगल बाइनरी में Data / Directory / Discipline CUE।** नेटिव डेस्कटॉप प्रोजेक्ट ट्री, `<10ms` लोकल कैटलॉग और इंटरैक्टिव वेब टोपोलॉजी।

![dcue डेमो](../../doc/assets/dcue-demo.gif)

## शुरुआत करें

[Releases](https://github.com/abysslover/dcue/releases) से `dcue-linux-x86_64` या `dcue-windows-x86_64.exe` डाउनलोड करें और चलाएँ:

```sh
install -m 0755 dcue-linux-x86_64 ~/.local/bin/dcue
dcue setup --code-root ~/projects --attach-lico --apply
dcue
```

`dcue` चलाने पर नेटिव डेस्कटॉप विंडो खुलती है (बिना पोर्ट खोले), `dcue -h` CLI कमांड दिखाता है, और `dcue --web` ब्राउज़र व्यू शुरू करता है।

## प्रोजेक्ट ट्री और स्टोरेज टियर विज़ुअलाइज़ करें

बिना किसी गहराई सीमा के लेज़ी-लोडिंग के साथ डोमेन, श्रेणियां और वास्तविक डायरेक्टरी खोलें — Hot/Warm स्टोरेज बार, 10-प्रकार फ़िल्टर और प्रतिबंधित फ़ोल्डरों के लिए मेटाडेटा-केवल `LOCK` सुरक्षा के साथ।

![dcue नेटिव GUI](../../doc/assets/dcue-gui.png)

## ब्राउज़र या Lico में संबंध देखें

कोड रेपो, Hot/Warm वर्कस्पेस, रेफ़रेंस रेपो और 3-split कंपोनेंट्स के बीच SVG टोपोलॉजी देखने के लिए `dcue --web` चलाएँ, या [Lico](https://github.com/abysslover/lico) से `dcue tree --json` जोड़ें।

![dcue वेब विज़ुअलाइज़ेशन](../../doc/assets/dcue-web.png)

## टर्मिनल या स्क्रिप्ट में उपयोग

```sh
dcue find my-project   # <10ms लोकल कैटलॉग खोज
dcue tree --json       # ट्री / स्टोरेज / टोपोलॉजी JSON स्नैपशॉट
dcue doctor            # रूट्स, मैनिफ़ेस्ट और सिमलिंक की जाँच
dcue gc                # सुरक्षित कैश GC (डिफ़ॉल्ट dry-run)
dcue repo list         # केंद्रीकृत रेफ़रेंस रेपो इंडेक्स
dcue comp check .      # 3-split कंपोनेंट जांच और SHA-256 रसीदें
```

## और जानें

| मुझे चाहिए | पढ़ें |
|---|---|
| डोमेन, रूट्स और policy.toml सेटअप | [गाइड / कॉन्फ़िगरेशन](../../doc/guide.md#configuration) |
| सभी CLI कमांड और शॉर्टकट | [गाइड / कमांड](../../doc/guide.md#commands-and-shortcuts) |
| Lico के साथ एकीकरण | [गाइड / Lico](../../doc/guide.md#lico-integration) |
| सोर्स से बिल्ड करें | [गाइड / बिल्ड](../../doc/guide.md#build-from-source) |
| प्रोजेक्ट को सपोर्ट करें | [GitHub Sponsors](https://github.com/sponsors/abysslover) |

बाहरी GUI या HTTP क्रेट के बिना 100% प्योर Rust सिंगल बाइनरी।

[MIT](../../LICENSE).
