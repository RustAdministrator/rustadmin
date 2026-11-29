import 'package:debounce_throttle/debounce_throttle.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:get/get.dart';

import '../remote_display_settings.dart';

Widget customImageQualityWidget({
  required double initQuality,
  required double initFps,
  required String initFpsMode,
  String initVideoProfile = kVideoProfileStandard,
  bool initTextGrayscale = false,
  int initTextBitrateKbps = kTextDefaultBitrateKbps,
  bool initTextDisableAudio = false,
  required Function(double)? setQuality,
  required Function(double)? setFps,
  required Function(String)? setFpsMode,
  Function(String)? setVideoProfile,
  Function(bool grayscale, int bitrateKbps, bool disableAudio)? setTextOptions,
  bool showTextProfile = false,
  required bool showFps,
  required bool showMoreQuality,
  bool showQuality = true,
  bool showFpsMode = true,
  bool showVideoProfile = false,
  String fpsLabel = 'FPS',
}) {
  return CustomImageQualityWidget(
    initQuality: initQuality,
    initFps: initFps,
    initFpsMode: initFpsMode,
    initVideoProfile: initVideoProfile,
    initTextGrayscale: initTextGrayscale,
    initTextBitrateKbps: initTextBitrateKbps,
    initTextDisableAudio: initTextDisableAudio,
    setQuality: setQuality,
    setFps: setFps,
    setFpsMode: setFpsMode,
    setVideoProfile: setVideoProfile,
    setTextOptions: setTextOptions,
    showTextProfile: showTextProfile,
    showFps: showFps,
    showMoreQuality: showMoreQuality,
    showQuality: showQuality,
    showFpsMode: showFpsMode,
    showVideoProfile: showVideoProfile,
    fpsLabel: fpsLabel,
  );
}

class CustomImageQualityWidget extends StatefulWidget {
  const CustomImageQualityWidget({
    super.key,
    required this.initQuality,
    required this.initFps,
    required this.initFpsMode,
    this.initVideoProfile = kVideoProfileStandard,
    this.initTextGrayscale = false,
    this.initTextBitrateKbps = kTextDefaultBitrateKbps,
    this.initTextDisableAudio = false,
    required this.setQuality,
    required this.setFps,
    required this.setFpsMode,
    this.setVideoProfile,
    this.setTextOptions,
    this.showTextProfile = false,
    required this.showFps,
    required this.showMoreQuality,
    this.showQuality = true,
    this.showFpsMode = true,
    this.showVideoProfile = false,
    this.fpsLabel = 'FPS',
    this.translateText,
  });

  final double initQuality;
  final double initFps;
  final String initFpsMode;
  final String initVideoProfile;
  final bool initTextGrayscale;
  final int initTextBitrateKbps;
  // The Text profile runs without sound.
  final bool initTextDisableAudio;
  final Function(double)? setQuality;
  final Function(double)? setFps;
  final Function(String)? setFpsMode;
  final Function(String)? setVideoProfile;
  final Function(bool grayscale, int bitrateKbps, bool disableAudio)?
      setTextOptions;
  // The host has the Text profile.
  final bool showTextProfile;
  final bool showFps;
  final bool showMoreQuality;
  final bool showQuality;
  final bool showFpsMode;
  final bool showVideoProfile;
  final String fpsLabel;
  final String Function(String)? translateText;

  @override
  State<CustomImageQualityWidget> createState() =>
      _CustomImageQualityWidgetState();
}

class _CustomImageQualityWidgetState extends State<CustomImageQualityWidget> {
  late final RxDouble _qualityValue;
  late final RxDouble _fpsValue;
  late final RxString _fpsModeValue;
  late final RxString _videoProfileValue;
  late final RxBool _textGrayscaleValue;
  late final RxInt _textBitrateValue;
  late final RxBool _textDisableAudioValue;
  late final RxBool _moreQualityChecked;
  late Debouncer<double> _debouncerQuality;
  late Debouncer<double> _debouncerFps;

  double _normalizedQuality(double value, bool showMoreQuality) {
    if (value < kMinQuality ||
        value > (showMoreQuality ? kMaxMoreQuality : kMaxQuality)) {
      return kDefaultQuality;
    }
    return value;
  }

  String _normalizedVideoProfile(String value) {
    final profile = normalizeVideoProfile(value);
    if (profile == kVideoProfileText && !widget.showTextProfile) {
      return kVideoProfileStandard;
    }
    return profile;
  }

  static int _normalizedTextBitrate(int value) =>
      kTextBitrateChoicesKbps.contains(value) ? value : kTextDefaultBitrateKbps;

  double _normalizedFps(double value) {
    if (value < kMinFps || value > kMaxFps) {
      return kDefaultFps;
    }
    return value;
  }

  Debouncer<double> _qualityDebouncer(double initialValue) {
    return Debouncer<double>(
      const Duration(milliseconds: 1000),
      onChanged: (value) {
        if (mounted) {
          widget.setQuality?.call(value);
        }
      },
      initialValue: initialValue,
    );
  }

  Debouncer<double> _fpsDebouncer(double initialValue) {
    return Debouncer<double>(
      const Duration(milliseconds: 1000),
      onChanged: (value) {
        if (mounted) {
          widget.setFps?.call(value);
        }
      },
      initialValue: initialValue,
    );
  }

  @override
  void initState() {
    super.initState();
    final quality = _normalizedQuality(
      widget.initQuality,
      widget.showMoreQuality,
    );
    final fps = _normalizedFps(widget.initFps);
    _qualityValue = quality.obs;
    _fpsValue = fps.obs;
    _fpsModeValue =
        (widget.initFpsMode == kCustomFpsModeFixed
                ? kCustomFpsModeFixed
                : kCustomFpsModeAdaptive)
            .obs;
    _videoProfileValue = _normalizedVideoProfile(widget.initVideoProfile).obs;
    _textGrayscaleValue = widget.initTextGrayscale.obs;
    _textBitrateValue = _normalizedTextBitrate(widget.initTextBitrateKbps).obs;
    _textDisableAudioValue = widget.initTextDisableAudio.obs;
    _moreQualityChecked = RxBool(quality > kMaxQuality);
    _debouncerQuality = _qualityDebouncer(quality);
    _debouncerFps = _fpsDebouncer(fps);
  }

  @override
  void didUpdateWidget(covariant CustomImageQualityWidget oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.initQuality != widget.initQuality ||
        oldWidget.showMoreQuality != widget.showMoreQuality) {
      final quality = _normalizedQuality(
        widget.initQuality,
        widget.showMoreQuality,
      );
      _debouncerQuality.cancel();
      _debouncerQuality = _qualityDebouncer(quality);
      _qualityValue.value = quality;
      _moreQualityChecked.value = quality > kMaxQuality;
    }
    if (oldWidget.initFps != widget.initFps) {
      final fps = _normalizedFps(widget.initFps);
      _debouncerFps.cancel();
      _debouncerFps = _fpsDebouncer(fps);
      _fpsValue.value = fps;
    }
    if (oldWidget.initFpsMode != widget.initFpsMode) {
      _fpsModeValue.value = widget.initFpsMode == kCustomFpsModeFixed
          ? kCustomFpsModeFixed
          : kCustomFpsModeAdaptive;
    }
    if (oldWidget.initVideoProfile != widget.initVideoProfile ||
        oldWidget.showTextProfile != widget.showTextProfile) {
      _videoProfileValue.value =
          _normalizedVideoProfile(widget.initVideoProfile);
    }
    if (oldWidget.initTextGrayscale != widget.initTextGrayscale) {
      _textGrayscaleValue.value = widget.initTextGrayscale;
    }
    if (oldWidget.initTextBitrateKbps != widget.initTextBitrateKbps) {
      _textBitrateValue.value =
          _normalizedTextBitrate(widget.initTextBitrateKbps);
    }
    if (oldWidget.initTextDisableAudio != widget.initTextDisableAudio) {
      _textDisableAudioValue.value = widget.initTextDisableAudio;
    }
  }

  @override
  void dispose() {
    _debouncerQuality.cancel();
    _debouncerFps.cancel();
    _qualityValue.close();
    _fpsValue.close();
    _fpsModeValue.close();
    _videoProfileValue.close();
    _textGrayscaleValue.close();
    _textBitrateValue.close();
    _textDisableAudioValue.close();
    _moreQualityChecked.close();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final qualityValue = _qualityValue;
    final fpsValue = _fpsValue;
    final fpsModeValue = _fpsModeValue;
    final videoProfileValue = _videoProfileValue;
    final moreQualityChecked = _moreQualityChecked;
    final debouncerQuality = _debouncerQuality;
    final debouncerFps = _debouncerFps;
    final setQuality = widget.setQuality;
    final setFps = widget.setFps;
    final setFpsMode = widget.setFpsMode;
    final setVideoProfile = widget.setVideoProfile;
    final showFps = widget.showFps;
    final showMoreQuality = widget.showMoreQuality;
    final showQuality = widget.showQuality;
    final showFpsMode = widget.showFpsMode;
    final showVideoProfile = widget.showVideoProfile;
    final showTextProfile = showVideoProfile && widget.showTextProfile;
    final setTextOptions = widget.setTextOptions;
    final textGrayscaleValue = _textGrayscaleValue;
    final textBitrateValue = _textBitrateValue;
    final textDisableAudioValue = _textDisableAudioValue;
    final translateText = widget.translateText ?? translate;
    // The Text profile sets quality and frame rate itself: a bitrate target and 10 frames a
    // second at most.
    bool textProfileSelected() =>
        showTextProfile && videoProfileValue.value == kVideoProfileText;

    void onMoreChanged(bool? value) {
      if (value == null) return;
      moreQualityChecked.value = value;
      if (!value && qualityValue.value > 100) {
        qualityValue.value = 100;
      }
      debouncerQuality.value = qualityValue.value;
    }

    return Column(
      children: [
        if (showQuality)
          Obx(
          () => textProfileSelected() ? const SizedBox.shrink() : Row(
            children: [
              Expanded(
                flex: 3,
                child: Slider(
                  key: const Key('custom-image-quality-slider'),
                  value: qualityValue.value,
                  min: kMinQuality,
                  max: moreQualityChecked.value ? kMaxMoreQuality : kMaxQuality,
                  divisions: moreQualityChecked.value
                      ? ((kMaxMoreQuality - kMinQuality) / 10).round()
                      : ((kMaxQuality - kMinQuality) / 5).round(),
                  onChanged: setQuality == null
                      ? null
                      : (double value) async {
                          qualityValue.value = value;
                          debouncerQuality.value = value;
                        },
                ),
              ),
              Expanded(
                flex: 1,
                child: Text(
                  '${qualityValue.value.round()}%',
                  style: const TextStyle(fontSize: 15),
                ),
              ),
              Expanded(
                flex: isMobile ? 2 : 1,
                child: Text(
                  translateText('Bitrate'),
                  style: const TextStyle(fontSize: 15),
                ),
              ),
              // mobile doesn't have enough space
              if (showMoreQuality && !isMobile)
                Expanded(
                  flex: 1,
                  child: Row(
                    children: [
                      Checkbox(
                        value: moreQualityChecked.value,
                        onChanged: onMoreChanged,
                      ),
                      Expanded(child: Text(translateText('More'))),
                    ],
                  ),
                ),
            ],
          ),
        ),
        if (showQuality && showMoreQuality && isMobile)
          Obx(
            () => textProfileSelected() ? const SizedBox.shrink() : Row(
              children: [
                Expanded(
                  child: Align(
                    alignment: Alignment.centerRight,
                    child: Checkbox(
                      value: moreQualityChecked.value,
                      onChanged: onMoreChanged,
                    ),
                  ),
                ),
                Expanded(child: Text(translateText('More'))),
              ],
            ),
          ),
        if (showVideoProfile)
          Obx(() {
            void selectVideoProfile(String value) {
              final normalized = _normalizedVideoProfile(value);
              videoProfileValue.value = normalized;
              setVideoProfile?.call(normalized);
            }

            return Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Text(
                  translateText('Video profile'),
                  style: const TextStyle(fontSize: 15),
                ),
                const SizedBox(height: 6),
                SizedBox(
                  width: double.infinity,
                  height: isMobile ? 48 : 40,
                  child: SegmentedButton<String>(
                    key: const Key('custom-image-video-profile-segmented'),
                    expandedInsets: EdgeInsets.zero,
                    showSelectedIcon: false,
                    segments: [
                      ButtonSegment(
                        value: kVideoProfileStandard,
                        label: FittedBox(
                          fit: BoxFit.scaleDown,
                          child: Text(
                            translateText('Standard'),
                            maxLines: 1,
                            softWrap: false,
                          ),
                        ),
                      ),
                      ButtonSegment(
                        value: kVideoProfileMovie,
                        label: FittedBox(
                          fit: BoxFit.scaleDown,
                          child: Text(
                            translateText('Movie mode'),
                            maxLines: 1,
                            softWrap: false,
                          ),
                        ),
                      ),
                      if (showTextProfile)
                        ButtonSegment(
                          value: kVideoProfileText,
                          label: FittedBox(
                            fit: BoxFit.scaleDown,
                            child: Text(
                              translateText('Text mode'),
                              maxLines: 1,
                              softWrap: false,
                            ),
                          ),
                        ),
                    ],
                    selected: {videoProfileValue.value},
                    onSelectionChanged: setVideoProfile == null
                        ? null
                        : (values) => selectVideoProfile(values.first),
                  ),
                ),
                const SizedBox(height: 6),
              ],
            );
          }),
        if (showTextProfile)
          Obx(() {
            if (!textProfileSelected()) return const SizedBox.shrink();
            void changeTextOptions(
                {bool? grayscale, int? bitrateKbps, bool? disableAudio}) {
              if (grayscale != null) textGrayscaleValue.value = grayscale;
              if (bitrateKbps != null) textBitrateValue.value = bitrateKbps;
              if (disableAudio != null) {
                textDisableAudioValue.value = disableAudio;
              }
              setTextOptions?.call(textGrayscaleValue.value,
                  textBitrateValue.value, textDisableAudioValue.value);
            }

            return Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Text(
                  translateText('Text mode bitrate'),
                  style: const TextStyle(fontSize: 15),
                ),
                const SizedBox(height: 6),
                SizedBox(
                  width: double.infinity,
                  height: isMobile ? 48 : 40,
                  child: SegmentedButton<int>(
                    key: const Key('custom-image-text-bitrate-segmented'),
                    expandedInsets: EdgeInsets.zero,
                    showSelectedIcon: false,
                    segments: [
                      for (final kbps in kTextBitrateChoicesKbps)
                        ButtonSegment(
                          value: kbps,
                          label: FittedBox(
                            fit: BoxFit.scaleDown,
                            child: Text(
                              kbps % 1000 == 0
                                  ? '${kbps ~/ 1000} ${translateText('Mbit/s')}'
                                  : '$kbps ${translateText('kbit/s')}',
                              maxLines: 1,
                              softWrap: false,
                            ),
                          ),
                        ),
                    ],
                    selected: {textBitrateValue.value},
                    onSelectionChanged: setTextOptions == null
                        ? null
                        : (values) =>
                            changeTextOptions(bitrateKbps: values.first),
                  ),
                ),
                Row(
                  children: [
                    Expanded(
                      child: Text(
                        translateText('Grayscale'),
                        style: const TextStyle(fontSize: 15),
                      ),
                    ),
                    Switch(
                      key: const Key('custom-image-text-grayscale-switch'),
                      value: textGrayscaleValue.value,
                      onChanged: setTextOptions == null
                          ? null
                          : (value) => changeTextOptions(grayscale: value),
                    ),
                  ],
                ),
                // Sound in the profile. Off: the host sends none while the session is in
                // it; leaving the profile returns the session's own sound setting.
                Row(
                  children: [
                    Expanded(
                      child: Text(
                        translateText('Text mode sound'),
                        style: const TextStyle(fontSize: 15),
                      ),
                    ),
                    Switch(
                      key: const Key('custom-image-text-sound-switch'),
                      value: !textDisableAudioValue.value,
                      onChanged: setTextOptions == null
                          ? null
                          : (value) =>
                              changeTextOptions(disableAudio: !value),
                    ),
                  ],
                ),
                Text(
                  translateText('text-mode-tip'),
                  style: Theme.of(context).textTheme.bodySmall,
                ),
                const SizedBox(height: 6),
              ],
            );
          }),
        if (showFps)
          Column(
            children: [
              Obx(
                () => textProfileSelected() ? const SizedBox.shrink() : Row(
                  children: [
                    Expanded(
                      flex: 3,
                      child: Slider(
                        key: const Key('custom-image-fps-slider'),
                        value: fpsValue.value,
                        min: kMinFps,
                        max: kMaxFps,
                        divisions: ((kMaxFps - kMinFps) / 5).round(),
                        onChanged: setFps == null
                            ? null
                            : (double value) async {
                                fpsValue.value = value;
                                debouncerFps.value = value;
                              },
                      ),
                    ),
                    Expanded(
                      flex: 1,
                      child: Text(
                        '${fpsValue.value.round()}',
                        style: const TextStyle(fontSize: 15),
                      ),
                    ),
                    Expanded(
                      flex: 2,
                      child: Text(
                        translateText(showVideoProfile &&
                                videoProfileValue.value == kVideoProfileMovie
                            ? 'Target FPS'
                            : widget.fpsLabel),
                        style: const TextStyle(fontSize: 15),
                      ),
                    ),
                  ],
                ),
              ),
              if (showFpsMode)
                Obx(() {
                if (showVideoProfile &&
                        videoProfileValue.value == kVideoProfileMovie ||
                    textProfileSelected()) {
                  return const SizedBox.shrink();
                }
                void selectFpsMode(String value) {
                  fpsModeValue.value = value;
                  setFpsMode?.call(value);
                }

                if (isMobile) {
                  return Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Text(
                        translateText('FPS mode'),
                        style: const TextStyle(fontSize: 15),
                      ),
                      const SizedBox(height: 6),
                      SizedBox(
                        width: double.infinity,
                        child: SegmentedButton<String>(
                          key: const Key('custom-image-fps-mode-segmented'),
                          expandedInsets: EdgeInsets.zero,
                          showSelectedIcon: false,
                          segments: [
                            ButtonSegment(
                              value: kCustomFpsModeAdaptive,
                              label: Text(
                                translateText('Adaptive FPS cap'),
                                maxLines: 2,
                                textAlign: TextAlign.center,
                              ),
                            ),
                            ButtonSegment(
                              value: kCustomFpsModeFixed,
                              label: Text(
                                translateText('Fixed FPS'),
                                maxLines: 2,
                                textAlign: TextAlign.center,
                              ),
                            ),
                          ],
                          selected: {fpsModeValue.value},
                          onSelectionChanged: setFpsMode == null
                              ? null
                              : (values) => selectFpsMode(values.first),
                        ),
                      ),
                    ],
                  );
                }

                return Row(
                  children: [
                    Expanded(
                      flex: 1,
                      child: Text(
                        translateText('FPS mode'),
                        style: const TextStyle(fontSize: 15),
                      ),
                    ),
                    Expanded(
                      flex: 3,
                      child: DropdownButton<String>(
                        key: const Key('custom-image-fps-mode-dropdown'),
                        value: fpsModeValue.value,
                        isExpanded: true,
                        onChanged: setFpsMode == null
                            ? null
                            : (value) {
                                if (value != null) {
                                  selectFpsMode(value);
                                }
                              },
                        items: [
                          DropdownMenuItem(
                            value: kCustomFpsModeAdaptive,
                            child: Text(translateText('Adaptive FPS cap')),
                          ),
                          DropdownMenuItem(
                            value: kCustomFpsModeFixed,
                            child: Text(translateText('Fixed FPS')),
                          ),
                        ],
                      ),
                    ),
                  ],
                );
              }),
            ],
          ),
      ],
    );
  }
}

customImageQualitySetting() {
  final qualitySetting = RemoteDisplaySettingsRegistry.customImageQuality;
  final fpsSetting = RemoteDisplaySettingsRegistry.customFps;
  final fpsModeSetting = RemoteDisplaySettingsRegistry.customFpsMode;
  final initQuality = remoteDisplaySettings.read(qualitySetting);
  final isQuanlityFixed = isOptionFixed(qualitySetting.key);
  final initFps = remoteDisplaySettings.read(fpsSetting);
  final isFpsFixed = isOptionFixed(fpsSetting.key);
  final initFpsMode = remoteDisplaySettings.read(fpsModeSetting);
  final isFpsModeFixed = isOptionFixed(fpsModeSetting.key);

  return customImageQualityWidget(
    initQuality: initQuality,
    initFps: initFps,
    initFpsMode: initFpsMode,
    setQuality: isQuanlityFixed
        ? null
        : (v) {
            remoteDisplaySettings.write(qualitySetting, v);
          },
    setFps: isFpsFixed
        ? null
        : (v) {
            remoteDisplaySettings.write(fpsSetting, v);
          },
    setFpsMode: isFpsModeFixed
        ? null
        : (v) {
            remoteDisplaySettings.write(fpsModeSetting, v);
          },
    showFps: true,
    showMoreQuality: true,
  );
}

List<Widget> ServerConfigImportExportWidgets(
  List<TextEditingController> controllers,
  List<RxString> errMsgs,
) {
  import() {
    Clipboard.getData(Clipboard.kTextPlain).then((value) {
      importConfig(controllers, errMsgs, value?.text);
    });
  }

  export() {
    final text = ServerConfig(
      idServer: controllers[0].text.trim(),
      relayServer: controllers[1].text.trim(),
      apiServer: controllers[2].text.trim(),
      key: controllers[3].text.trim(),
    ).encode();
    debugPrint("ServerConfig export: $text");
    Clipboard.setData(ClipboardData(text: text));
    showToast(translate('Export server configuration successfully'));
  }

  return [
    Tooltip(
      message: translate('Import server config'),
      child: IconButton(
        icon: Icon(Icons.paste, color: Colors.grey),
        onPressed: import,
      ),
    ),
    Tooltip(
      message: translate('Export Server Config'),
      child: IconButton(
        icon: Icon(Icons.copy, color: Colors.grey),
        onPressed: export,
      ),
    ),
  ];
}

List<UserDefaultToggleSetting> otherDefaultSettings() =>
    RemoteDisplaySettingsRegistry.visibleToggles(
      desktop: isDesktop,
      webDesktop: isWebDesktop,
    );

class TrackpadSpeedWidget extends StatefulWidget {
  final SimpleWrapper<int> value;
  // If null, no debouncer will be applied.
  final Function(int)? onDebouncer;

  TrackpadSpeedWidget({Key? key, required this.value, this.onDebouncer});

  @override
  TrackpadSpeedWidgetState createState() => TrackpadSpeedWidgetState();
}

class TrackpadSpeedWidgetState extends State<TrackpadSpeedWidget> {
  final TextEditingController _controller = TextEditingController();
  late final Debouncer<int> debouncerSpeed;

  set value(int v) => widget.value.value = v;
  int get value => widget.value.value;

  void updateValue(int newValue) {
    setState(() {
      value = newValue.clamp(kMinTrackpadSpeed, kMaxTrackpadSpeed);
      // Scale the trackpad speed value to a percentage for display purposes.
      _controller.text = value.toString();
      if (widget.onDebouncer != null) {
        debouncerSpeed.setValue(value);
      }
    });
  }

  @override
  void initState() {
    super.initState();
    debouncerSpeed = Debouncer<int>(
      Duration(milliseconds: 1000),
      onChanged: widget.onDebouncer,
      initialValue: widget.value.value,
    );
  }

  @override
  Widget build(BuildContext context) {
    if (_controller.text.isEmpty) {
      _controller.text = value.toString();
    }
    return Row(
      children: [
        Expanded(
          flex: 3,
          child: Slider(
            value: value.toDouble(),
            min: kMinTrackpadSpeed.toDouble(),
            max: kMaxTrackpadSpeed.toDouble(),
            divisions: ((kMaxTrackpadSpeed - kMinTrackpadSpeed) / 10).round(),
            onChanged: (double v) => updateValue(v.round()),
          ),
        ),
        Expanded(
          flex: 1,
          child: Row(
            children: [
              SizedBox(
                width: 56,
                child: TextField(
                  controller: _controller,
                  keyboardType: TextInputType.number,
                  textAlign: TextAlign.center,
                  onSubmitted: (text) {
                    int? v = int.tryParse(text);
                    if (v != null) {
                      updateValue(v);
                    }
                  },
                  style: const TextStyle(fontSize: 13),
                  decoration: InputDecoration(
                    contentPadding: EdgeInsets.symmetric(
                      vertical: 8.0,
                      horizontal: 12.0,
                    ),
                  ),
                ),
              ).marginOnly(right: 8.0),
              Text('%', style: const TextStyle(fontSize: 15)),
            ],
          ),
        ),
      ],
    );
  }
}
