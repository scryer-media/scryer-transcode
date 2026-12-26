//! `org.havi.ui`: scenes, screen devices and their configurations, remote
//! control capabilities, and the frame accurate animations.

use super::awt::{KEY_EVENT, close, color, dimension, empty, focus_owner, get, listeners, point, rect_of, set, set_active, set_all, set_visible};
use super::draw::{blank_image, draw_whole};
use super::lang::{elements, object_array, same, value_equals};
use super::util::{get as entry_of, integer, put};
use super::{NativeFn, Natives, Statics, no, nothing, null, yes};
use crate::draw::ListenerKind;
use crate::player::{KEY_PRESSED, Topic};
use crate::vm::Vm;
use crate::vm::flow::{Exc, Outcome, raise};
use crate::vm::value::{Arguments, NULL, Ref, Value};

/// What each screen device offers: size in pixels.
const CONFIGURATIONS: [(i32, i32); 7] = [(1920, 1080), (1280, 720), (720, 480), (720, 480), (720, 576), (720, 576), (960, 540)];

const PIXEL_RESOLUTION: i32 = 8;

const REQUIRED: i32 = 1;
const DONT_CARE: i32 = 3;
const REQUIRED_NOT: i32 = 5;

/// Where the priority of a preference is kept beside its object.
const PRIORITY: i32 = 1 << 20;

#[derive(Clone, Copy)]
enum Device {
    Video,
    Graphics,
    Background,
}

impl Device {
    fn class(self) -> &'static str {
        match self {
            Device::Video => "org/havi/ui/HVideoDevice",
            Device::Graphics => "org/havi/ui/HGraphicsDevice",
            Device::Background => "org/havi/ui/HBackgroundDevice",
        }
    }

    fn configuration(self, stereoscopic: bool) -> &'static str {
        match (self, stereoscopic) {
            (Device::Video, false) => "org/havi/ui/HVideoConfiguration",
            (Device::Graphics, false) => "org/havi/ui/HGraphicsConfiguration",
            (Device::Background, false) => "org/havi/ui/HStillImageBackgroundConfiguration",
            (Device::Video, true) => "org/blurayx/s3d/ui/HVideoConfigurationS3D",
            (Device::Graphics, true) => "org/blurayx/s3d/ui/HGraphicsConfigurationS3D",
            (Device::Background, true) => "org/blurayx/s3d/ui/HBackgroundConfigurationS3D",
        }
    }

    fn template(self) -> &'static str {
        match self {
            Device::Video => "org/havi/ui/HVideoConfigTemplate",
            Device::Graphics => "org/havi/ui/HGraphicsConfigTemplate",
            Device::Background => "org/havi/ui/HBackgroundConfigTemplate",
        }
    }
}

fn is_stereoscopic(vm: &Vm, template: Ref) -> bool {
    ["org/blurayx/s3d/ui/HVideoConfigTemplateS3D", "org/blurayx/s3d/ui/HGraphicsConfigTemplateS3D", "org/blurayx/s3d/ui/HBackgroundConfigTemplateS3D"]
        .iter()
        .any(|class| vm.is_instance(template, class))
}

fn preferences(vm: &mut Vm, template: Ref) -> Outcome<Ref> {
    let map = vm.field_ref(template, "preferences");
    if !map.is_null() {
        return Ok(map);
    }
    let map = vm.make("java/util/HashMap", &[])?;
    vm.set_field(template, "preferences", Value::Ref(map));
    Ok(map)
}

fn prefer(vm: &mut Vm, template: Ref, kind: i32, object: Ref, priority: i32) -> Outcome<()> {
    let map = preferences(vm, template)?;
    let (kind_key, priority_key, priority) = (integer(vm, kind)?, integer(vm, kind | PRIORITY)?, integer(vm, priority)?);
    put(vm, map, kind_key, object)?;
    put(vm, map, priority_key, priority)?;
    Ok(())
}

fn preference(vm: &mut Vm, template: Ref, kind: i32) -> Outcome<(Ref, i32)> {
    let map = preferences(vm, template)?;
    let (kind_key, priority_key) = (integer(vm, kind)?, integer(vm, kind | PRIORITY)?);
    let object = entry_of(vm, map, kind_key)?.unwrap_or(Ref::NULL);
    let priority = match entry_of(vm, map, priority_key)? {
        Some(priority) => match super::lang::unboxed(vm, priority)? {
            Value::Int(priority) => priority,
            _ => DONT_CARE,
        },
        None => DONT_CARE,
    };
    Ok((object, priority))
}

/// The configuration of the title's own resolution.
fn title_configuration(vm: &Vm) -> usize {
    let size = vm.player.object.size();
    CONFIGURATIONS.iter().position(|other| *other == size).unwrap_or(0)
}

fn new_configuration(vm: &mut Vm, device: Device, index: usize, template: Ref) -> Outcome<Ref> {
    let class = device.configuration(!template.is_null() && is_stereoscopic(vm, template));
    vm.make(class, &[("index", Value::Int(index as i32)), ("template", Value::Ref(template))])
}

fn current(vm: &mut Vm, device: Device, r: Ref) -> Outcome {
    let configuration = vm.field_ref(r, "config");
    if !configuration.is_null() {
        return Ok(Value::Ref(configuration));
    }
    let index = title_configuration(vm);
    let configuration = new_configuration(vm, device, index, Ref::NULL)?;
    vm.set_field(r, "config", Value::Ref(configuration));
    Ok(Value::Ref(configuration))
}

fn qualifies(vm: &mut Vm, template: Ref, index: usize) -> Outcome<bool> {
    let (object, priority) = preference(vm, template, PIXEL_RESOLUTION)?;
    if object.is_null() || !matches!(priority, REQUIRED | REQUIRED_NOT) {
        return Ok(true);
    }
    let wanted = rect_of(vm, object);
    let matches = CONFIGURATIONS.get(index) == Some(&(wanted.width, wanted.height));
    Ok(matches == (priority == REQUIRED))
}

/// The configuration in use when it fits the template, or else the first
/// that does.
fn best(vm: &mut Vm, device: Device, a: &[Value]) -> Outcome {
    let mut template = a.at(1);
    if template.is_null() {
        return Ok(NULL);
    }
    if vm.payload(template)?.array_length().is_some() {
        template = elements(vm, template)?.first().copied().unwrap_or(Ref::NULL);
        if template.is_null() {
            return Ok(NULL);
        }
    }
    let Value::Ref(now) = current(vm, device, a.this())? else { return Ok(NULL) };
    let now = vm.field_int(now, "index").max(0) as usize;
    for index in std::iter::once(now).chain(0..CONFIGURATIONS.len()) {
        if qualifies(vm, template, index)? {
            // The template goes along, so the mode asked for can be read
            // back from the configuration.
            return new_configuration(vm, device, index, template).map(Value::Ref);
        }
    }
    Ok(NULL)
}

fn all_configurations(vm: &mut Vm, device: Device) -> Outcome {
    let mut all = Vec::new();
    for index in 0..CONFIGURATIONS.len() {
        all.push(new_configuration(vm, device, index, Ref::NULL)?);
    }
    object_array(vm, device.configuration(false), all).map(Value::Ref)
}

fn configure(vm: &mut Vm, a: &[Value]) -> Outcome {
    if a.at(1).is_null() {
        return raise(Exc::NullPointer, "");
    }
    vm.set_field(a.this(), "config", a.value(1));
    Ok(Value::Int(1))
}

fn template_of(vm: &mut Vm, device: Device, r: Ref) -> Outcome {
    let template = vm.field_ref(r, "template");
    let template = if template.is_null() { vm.make(device.template(), &[])? } else { template };
    if preference(vm, template, PIXEL_RESOLUTION)?.0.is_null() {
        let (width, height) = size_of_configuration(vm, r);
        if let Value::Ref(size) = dimension(vm, width, height)? {
            prefer(vm, template, PIXEL_RESOLUTION, size, REQUIRED)?;
        }
    }
    Ok(Value::Ref(template))
}

fn size_of_configuration(vm: &Vm, r: Ref) -> (i32, i32) {
    let index = usize::try_from(vm.field_int(r, "index")).unwrap_or(0);
    CONFIGURATIONS.get(index).copied().unwrap_or((1920, 1080))
}

/// The members a device has for its own kind of configuration.
macro_rules! device {
    ($device:ident, $set:literal) => {
        &[
            ("getBestConfiguration", "", |vm, a| best(vm, Device::$device, a)),
            ("getCurrentConfiguration", "", |vm, a| current(vm, Device::$device, a.this())),
            ("getDefaultConfiguration", "", |vm, _| {
                let index = title_configuration(vm);
                new_configuration(vm, Device::$device, index, Ref::NULL).map(Value::Ref)
            }),
            ("getConfigurations", "", |vm, _| all_configurations(vm, Device::$device)),
            ($set, "", configure),
        ]
    };
}

fn shared_device(vm: &mut Vm, device: Device) -> Outcome {
    vm.single(device.class())
}

fn device_list(vm: &mut Vm, device: Device) -> Outcome {
    let Value::Ref(only) = shared_device(vm, device)? else { return Ok(NULL) };
    object_array(vm, device.class(), vec![only]).map(Value::Ref)
}

fn denied(_: &mut Vm, _: &[Value]) -> Outcome {
    raise(Exc::PermissionDenied, "")
}

const SCREEN_DEVICE: &[(&str, &str, NativeFn)] = &[
    ("reserveDevice", "", yes),
    ("releaseDevice", "", nothing),
    ("getClient", "", null),
    ("getScreenAspectRatio", "", |vm, _| dimension(vm, 16, 9)),
    ("getIDstring", "", |vm, _| vm.string("screen")),
    ("getFlickerFilter", "", no),
    ("addScreenConfigurationListener", "", nothing),
    ("removeScreenConfigurationListener", "", nothing),
    ("addResourceStatusEventListener", "", nothing),
    ("removeResourceStatusEventListener", "", nothing),
];

// ----- scenes -----

fn own_scene(vm: &mut Vm, _: &[Value]) -> Outcome {
    let app = vm.current.app;
    vm.scene_of(app).map(Value::Ref)
}

fn dispose_scene(vm: &mut Vm, scene: Ref) -> Outcome<()> {
    if scene.is_null() {
        return Ok(());
    }
    empty(vm, scene)?;
    close(vm, scene)?;
    for app in &mut vm.player.apps {
        if app.scene == scene {
            app.scene = Ref::NULL;
            app.focus = Ref::NULL;
        }
    }
    Ok(())
}

const SCENE: &[(&str, &str, NativeFn)] = &[
    ("dispose", "", |vm, a| dispose_scene(vm, a.this()).map(|()| Value::Nothing)),
    ("setActive", "", |vm, a| set_active(vm, a.this(), a.flag(1)).map(|()| Value::Nothing)),
    ("getFocusOwner", "", |vm, a| Ok(Value::Ref(focus_owner(vm, a.this())))),
    ("getBackgroundMode", "", |_, _| Ok(Value::Int(0))),
    ("setBackgroundMode", "", nothing),
    ("setBackgroundImage", "", nothing),
    ("getBackgroundImage", "", null),
    ("setRenderMode", "", yes),
    ("getRenderMode", "", |_, _| Ok(Value::Int(0))),
    ("getHSceneTemplate", "", null),
    ("addShortcut", "", no),
    ("removeShortcut", "", nothing),
    ("enableShortcuts", "", nothing),
    ("isEnableShortcuts", "", no),
    ("setVisible", "", |vm, a| set_visible(vm, a.this(), a.flag(1)).map(|()| Value::Nothing)),
];

const ORDERING: &[(&str, &str, NativeFn)] = &[
    ("addBefore", "", |vm, a| order(vm, a, 0)),
    ("addAfter", "", |vm, a| order(vm, a, 1)),
    ("popToFront", "", |vm, a| reorder(vm, a, false)),
    ("pushToBack", "", |vm, a| reorder(vm, a, true)),
    ("pop", "", no),
    ("push", "", no),
];

fn order(vm: &mut Vm, a: &[Value], after: usize) -> Outcome {
    let Some(at) = vm.component(a.this())?.children.iter().position(|child| *child == a.at(2)) else { return Ok(NULL) };
    vm.call(a.this(), "add", "(Ljava/awt/Component;I)Ljava/awt/Component;", &[a.value(1), Value::Int((at + after) as i32)])
}

fn reorder(vm: &mut Vm, a: &[Value], back: bool) -> Outcome {
    let children = &mut vm.component_mut(a.this())?.children;
    let Some(at) = children.iter().position(|child| *child == a.at(1)) else { return Ok(Value::Int(0)) };
    let child = children.remove(at);
    children.insert(if back { children.len() } else { 0 }, child);
    vm.repaint(a.this())?;
    Ok(Value::Int(1))
}

// ----- animations -----

/// Shows an image where the animation is.
fn publish(vm: &mut Vm, animation: Ref, image: Ref) -> Outcome {
    let pen = vm.component_pen(animation)?;
    draw_whole(vm, &[Value::Ref(pen), Value::Ref(image), Value::Int(0), Value::Int(0)])
}

fn animation(vm: &mut Vm, class: &str, size: Ref) -> Outcome<Ref> {
    let size = rect_of(vm, size);
    let class = vm.load(crate::vm::class::LoaderId::default(), class)?;
    let r = vm.instantiate(class)?;
    vm.component_mut(r)?.bounds = size;
    Ok(r)
}

fn is_running(vm: &mut Vm, a: &[Value], running: bool) -> Outcome {
    vm.set_field(a.this(), "running", Value::of(running));
    Ok(Value::Nothing)
}

fn code_of(vm: &Vm, a: &[Value]) -> i32 {
    vm.field_int(a.this(), "code")
}

/// The colours of the coloured keys.
fn key_color(code: i32) -> Option<i32> {
    match code {
        403 => Some(0xff_0000),
        404 => Some(0x00_ff00),
        405 => Some(0xff_ff00),
        406 => Some(0x00_00ff),
        _ => None,
    }
}

const TEMPLATE: &[(&str, &str, NativeFn)] = &[
    ("<init>", "", nothing),
    ("setPreference", "(II)", |vm, a| {
        let present = integer(vm, 1)?;
        prefer(vm, a.this(), a.int(1), present, a.int(2)).map(|()| Value::Nothing)
    }),
    ("setPreference", "", |vm, a| prefer(vm, a.this(), a.int(1), a.at(2), a.int(3)).map(|()| Value::Nothing)),
    ("getPreferenceObject", "", |vm, a| Ok(Value::Ref(preference(vm, a.this(), a.int(1))?.0))),
    ("getPreferencePriority", "", |vm, a| Ok(Value::Int(preference(vm, a.this(), a.int(1))?.1))),
    ("isConfigSupported", "", |vm, a| {
        let index = usize::try_from(vm.field_int(a.at(1), "index")).unwrap_or(0);
        qualifies(vm, a.this(), index).map(Value::of)
    }),
];

const ACTION: &[(&str, &str, NativeFn)] = listeners!("addHActionListener", "removeHActionListener", Action);

pub(super) const NATIVES: Natives = &[
    (
        "org/havi/ui/HScreen",
        &[
            ("getDefaultHScreen", "", |vm, _| vm.single("org/havi/ui/HScreen")),
            ("getHScreens", "", |vm, _| {
                let Value::Ref(only) = vm.single("org/havi/ui/HScreen")? else { return Ok(NULL) };
                object_array(vm, "org/havi/ui/HScreen", vec![only]).map(Value::Ref)
            }),
            ("getDefaultHVideoDevice", "", |vm, _| shared_device(vm, Device::Video)),
            ("getDefaultHGraphicsDevice", "", |vm, _| shared_device(vm, Device::Graphics)),
            ("getDefaultHBackgroundDevice", "", |vm, _| shared_device(vm, Device::Background)),
            ("getHVideoDevices", "", |vm, _| device_list(vm, Device::Video)),
            ("getHGraphicsDevices", "", |vm, _| device_list(vm, Device::Graphics)),
            ("getHBackgroundDevices", "", |vm, _| device_list(vm, Device::Background)),
            ("getCoherentScreenConfigurations", "", null),
            ("setCoherentScreenConfigurations", "", yes),
        ],
    ),
    ("org/havi/ui/HScreenDevice", SCREEN_DEVICE),
    ("org/havi/ui/HVideoDevice", device!(Video, "setVideoConfiguration")),
    ("org/havi/ui/HVideoDevice", &[("getVideoSource", "", denied), ("getVideoController", "", denied)]),
    ("org/havi/ui/HGraphicsDevice", device!(Graphics, "setGraphicsConfiguration")),
    ("org/havi/ui/HBackgroundDevice", device!(Background, "setBackgroundConfiguration")),
    (
        "org/havi/ui/HScreenConfiguration",
        &[
            ("<init>", "", nothing),
            ("getPixelResolution", "", |vm, a| {
                let (width, height) = size_of_configuration(vm, a.this());
                dimension(vm, width, height)
            }),
            ("getPixelAspectRatio", "", |vm, a| match vm.field_int(a.this(), "index") {
                2 => dimension(vm, 8, 9),
                3 => dimension(vm, 32, 27),
                4 => dimension(vm, 16, 15),
                5 => dimension(vm, 64, 45),
                _ => dimension(vm, 1, 1),
            }),
            ("getScreenArea", "", |vm, _| {
                vm.make("org/havi/ui/HScreenRectangle", &[("width", Value::Float(1.0)), ("height", Value::Float(1.0))]).map(Value::Ref)
            }),
            ("getOffset", "", |vm, _| point(vm, 0, 0)),
            ("convertTo", "", |_, a| Ok(a.value(2))),
            ("getInterlaced", "", no),
            ("getFlickerFilter", "", no),
            ("equals", "", |vm, a| {
                let is_same_kind = vm.is_instance(a.at(1), "org/havi/ui/HScreenConfiguration");
                Ok(Value::of(is_same_kind && vm.field_int(a.this(), "index") == vm.field_int(a.at(1), "index")))
            }),
            ("hashCode", "", get!("index")),
        ],
    ),
    (
        "org/havi/ui/HVideoConfiguration",
        &[("getConfigTemplate", "", |vm, a| template_of(vm, Device::Video, a.this())), ("getDevice", "", |vm, _| shared_device(vm, Device::Video))],
    ),
    (
        "org/havi/ui/HGraphicsConfiguration",
        &[
            ("getConfigTemplate", "", |vm, a| template_of(vm, Device::Graphics, a.this())),
            ("getDevice", "", |vm, _| shared_device(vm, Device::Graphics)),
            ("getPunchThroughColor", "", null),
            ("getCompatibleImage", "", |_, a| Ok(a.value(1))),
            ("getAllFonts", "", |vm, _| {
                let font = super::awt::default_font(vm)?;
                object_array(vm, "java/awt/Font", vec![font]).map(Value::Ref)
            }),
            ("dispose", "", nothing),
        ],
    ),
    ("org/blurayx/s3d/ui/HGraphicsConfigurationS3D", &[("setOffsetValue", "", nothing), ("getOffsetValue", "", no)]),
    (
        "org/havi/ui/HBackgroundConfiguration",
        &[
            ("getConfigTemplate", "", |vm, a| template_of(vm, Device::Background, a.this())),
            ("getDevice", "", |vm, _| shared_device(vm, Device::Background)),
            ("getColor", "", |vm, _| color(vm, 0xff << 24)),
            ("setColor", "", nothing),
        ],
    ),
    ("org/havi/ui/HStillImageBackgroundConfiguration", &[("displayImage", "", nothing)]),
    ("org/havi/ui/HScreenConfigTemplate", TEMPLATE),
    (
        "org/havi/ui/HSceneFactory",
        &[
            ("getInstance", "", |vm, _| vm.single("org/havi/ui/HSceneFactory")),
            ("getDefaultHScene", "", own_scene),
            ("getFullScreenScene", "", own_scene),
            ("getBestScene", "", own_scene),
            ("getBestSceneTemplate", "", null),
            ("resizeScene", "", |_, a| Ok(a.value(2))),
            ("dispose", "", |vm, a| dispose_scene(vm, a.at(1)).map(|()| Value::Nothing)),
        ],
    ),
    ("org/havi/ui/HScene", SCENE),
    ("org/havi/ui/HScene", listeners!("addWindowListener", "removeWindowListener", Window)),
    ("org/havi/ui/HScene", ORDERING),
    ("org/havi/ui/HContainer", ORDERING),
    ("org/havi/ui/HSceneTemplate", TEMPLATE),
    ("org/havi/ui/HVisible", ACTION),
    (
        "org/havi/ui/HScreenRectangle",
        &[
            ("<init>", "", |vm, a| set_all(vm, a, 1, &["x", "y", "width", "height"])),
            ("setLocation", "", |vm, a| set_all(vm, a, 1, &["x", "y"])),
            ("setSize", "", |vm, a| set_all(vm, a, 1, &["width", "height"])),
            ("equals", "", value_equals),
        ],
    ),
    ("org/havi/ui/HScreenPoint", &[("<init>", "", |vm, a| set_all(vm, a, 1, &["x", "y"])), ("setLocation", "", |vm, a| set_all(vm, a, 1, &["x", "y"]))]),
    (
        "org/havi/ui/HScreenDimension",
        &[("<init>", "", |vm, a| set_all(vm, a, 1, &["width", "height"])), ("setSize", "", |vm, a| set_all(vm, a, 1, &["width", "height"]))],
    ),
    (
        "org/havi/ui/HBackgroundImage",
        &[
            ("<init>", "", nothing),
            ("load", "", |vm, a| {
                const LOADED: i32 = 1;
                let event = vm.make("org/havi/ui/event/HBackgroundImageEvent", &[("source", a.value(0)), ("id", Value::Int(LOADED))])?;
                let kind = crate::vm::thread::QueueKind::Awt;
                vm.notify_listener(a.at(1), kind, 0, "imageLoaded", "(Lorg/havi/ui/event/HBackgroundImageEvent;)V", event)?;
                Ok(Value::Nothing)
            }),
            ("getWidth", "", |_, _| Ok(Value::Int(1920))),
            ("getHeight", "", |_, _| Ok(Value::Int(1080))),
            ("flush", "", nothing),
        ],
    ),
    ("org/havi/ui/event/HBackgroundImageEvent", &[("getID", "", get!("id"))]),
    ("org/havi/ui/event/HRcEvent", KEY_EVENT),
    (
        "org/havi/ui/event/HKeyCapabilities",
        &[
            ("getInputDeviceSupported", "", yes),
            ("isSupported", "", |_, a| {
                let code = a.int(0);
                Ok(Value::of(matches!(code, 10 | 37..=40 | 48..=57 | 403..=465)))
            }),
        ],
    ),
    (
        "org/havi/ui/event/HRcCapabilities",
        &[("getRepresentation", "", |vm, a| vm.make("org/havi/ui/event/HEventRepresentation", &[("code", a.value(0))]).map(Value::Ref))],
    ),
    (
        "org/havi/ui/event/HEventRepresentation",
        &[
            ("isSupported", "", yes),
            // A name, and a colour where the key has one.
            ("getType", "", |vm, a| Ok(Value::Int(if key_color(code_of(vm, a)).is_some() { 1 | 2 } else { 1 }))),
            ("getColor", "", |vm, a| match key_color(code_of(vm, a)) {
                Some(value) => color(vm, value | 0xff << 24),
                None => Ok(NULL),
            }),
            ("getString", "", |vm, a| {
                let code = code_of(vm, a);
                vm.string(&match u8::try_from(code) {
                    Ok(digit @ b'0'..=b'9') => char::from(digit).to_string(),
                    _ => format!("key {code}"),
                })
            }),
            ("getSymbol", "", null),
        ],
    ),
    (
        "org/bluray/ui/FrameAccurateAnimation",
        &[
            ("start", "", |vm, a| {
                is_running(vm, a, true)?;
                let images = vm.field_ref(a.this(), "images");
                if images.is_null() {
                    return Ok(Value::Nothing);
                }
                // The last picture is what such an animation leaves on the
                // screen; the ones before it are not told apart.
                match elements(vm, images)?.last() {
                    Some(image) => publish(vm, a.this(), *image).map(|_| Value::Nothing),
                    None => Ok(Value::Nothing),
                }
            }),
            ("stop", "", |vm, a| is_running(vm, a, false)),
            ("isAnimated", "", get!("running")),
            ("destroy", "", |vm, a| {
                is_running(vm, a, false)?;
                set_visible(vm, a.this(), false).map(|()| Value::Nothing)
            }),
            ("resetFAA", "", nothing),
            ("setPriority", "", nothing),
            ("setFrameRate", "", yes),
        ],
    ),
    (
        "org/bluray/ui/ImageFrameAccurateAnimation",
        &[
            ("getInstance", "", |vm, a| {
                let r = animation(vm, "org/bluray/ui/ImageFrameAccurateAnimation", a.at(1))?;
                vm.set_field(r, "images", a.value(0));
                Ok(Value::Ref(r))
            }),
            ("getImages", "", get!("images")),
            ("setPlayMode", "", nothing),
        ],
    ),
    (
        "org/bluray/ui/SyncFrameAccurateAnimation",
        &[
            ("getInstance", "", |vm, a| {
                let r = animation(vm, "org/bluray/ui/SyncFrameAccurateAnimation", a.at(0))?;
                let size = rect_of(vm, a.at(0));
                let image = blank_image(vm, "org/dvb/ui/DVBBufferedImage", size.width, size.height)?;
                vm.set_field(r, "image", image);
                Ok(Value::Ref(r))
            }),
            ("startDrawing", "", |vm, a| {
                let image = vm.field_ref(a.this(), "image");
                vm.call(image, "getGraphics", "()Ljava/awt/Graphics;", &[])
            }),
            ("finishDrawing", "", |vm, a| {
                let image = vm.field_ref(a.this(), "image");
                publish(vm, a.this(), image)
            }),
            ("getAnimationFrameTime", "", |vm, _| Ok(Value::Long(vm.now as i64))),
        ],
    ),
    ("org/bluray/ui/AnimationParameters", &[("<init>", "", nothing)]),
    ("org/bluray/ui/FAATrigger", &[("<init>", "", set!("startMode"))]),
    (
        "org/blurayx/s3d/ui/S3DProperty",
        &[("equals", "", |vm, a| {
            let equal = vm.field_int(a.this(), "kind") == vm.field_int(a.at(1), "kind") && !a.at(1).is_null();
            Ok(Value::of(equal || same(vm, a.this(), a.at(1))?))
        })],
    ),
    (
        "org/dvb/event/EventManager",
        &[
            ("getInstance", "", |vm, _| vm.single("org/dvb/event/EventManager")),
            ("addUserEventListener", "(Lorg/dvb/event/UserEventListener;Lorg/davic/resources/ResourceClient;", |vm, a| {
                if a.at(2).is_null() {
                    return raise(Exc::IllegalArgument, "no client");
                }
                listen_for_keys(vm, a.at(1), a.at(3), true)?;
                Ok(Value::Int(1))
            }),
            ("addUserEventListener", "", |vm, a| listen_for_keys(vm, a.at(1), a.at(2), false).map(|()| Value::Nothing)),
            ("removeUserEventListener", "", |vm, a| {
                vm.player.unsubscribe(Topic::Keys, a.at(1));
                Ok(Value::Nothing)
            }),
            ("addExclusiveAccessToAWTEvent", "", yes),
            ("removeExclusiveAccessToAWTEvent", "", nothing),
            ("addResourceStatusEventListener", "", nothing),
            ("removeResourceStatusEventListener", "", nothing),
        ],
    ),
    (
        "org/dvb/event/UserEventRepository",
        &[
            ("<init>", "", |vm, a| {
                let events = super::util::new_list(vm, Vec::new())?;
                vm.set_field(a.this(), "events", Value::Ref(events));
                vm.set_field(a.this(), "name", if a.len() > 1 { a.value(1) } else { NULL });
                Ok(Value::Nothing)
            }),
            ("getName", "", get!("name")),
            ("getClient", "", null),
            ("addUserEvent", "", |vm, a| {
                let events = vm.field_ref(a.this(), "events");
                vm.call(events, "add", "(Ljava/lang/Object;)Z", &[a.value(1)])?;
                Ok(Value::Nothing)
            }),
            ("removeUserEvent", "", |vm, a| {
                let (kind, code) = (vm.field_int(a.at(1), "kind"), vm.field_int(a.at(1), "code"));
                forget_keys(vm, a.this(), &[code], Some(kind))
            }),
            ("addKey", "", |vm, a| add_keys(vm, a.this(), &[a.int(1)])),
            ("removeKey", "", |vm, a| forget_keys(vm, a.this(), &[a.int(1)], None)),
            ("addAllArrowKeys", "", |vm, a| add_keys(vm, a.this(), &ARROWS)),
            ("removeAllArrowKeys", "", |vm, a| forget_keys(vm, a.this(), &ARROWS, None)),
            ("addAllColourKeys", "", |vm, a| add_keys(vm, a.this(), &COLOURED)),
            ("removeAllColourKeys", "", |vm, a| forget_keys(vm, a.this(), &COLOURED, None)),
            ("addAllNumericKeys", "", |vm, a| add_keys(vm, a.this(), &DIGITS)),
            ("removeAllNumericKeys", "", |vm, a| forget_keys(vm, a.this(), &DIGITS, None)),
            ("getUserEvent", "", |vm, a| {
                let events = vm.field_ref(a.this(), "events");
                let events = super::util::items_of(vm, events)?;
                object_array(vm, "org/dvb/event/UserEvent", events).map(Value::Ref)
            }),
        ],
    ),
    (
        "org/dvb/event/OverallRepository",
        &[("<init>", "", |vm, a| {
            let events = super::util::new_list(vm, Vec::new())?;
            vm.set_field(a.this(), "events", Value::Ref(events));
            vm.set_field(a.this(), "name", if a.len() > 1 { a.value(1) } else { NULL });
            for keys in [ARROWS.as_slice(), COLOURED.as_slice(), DIGITS.as_slice()] {
                add_keys(vm, a.this(), keys)?;
            }
            Ok(Value::Nothing)
        })],
    ),
    (
        "org/dvb/event/UserEvent",
        &[
            ("<init>", "(Ljava/lang/Object;IIIIJ)", |vm, a| set_all(vm, a, 1, &["source", "family", "kind", "code", "modifiers", "when"])),
            ("<init>", "(Ljava/lang/Object;ICJ)", |vm, a| {
                vm.set_field(a.this(), "kind", Value::Int(crate::player::KEY_TYPED));
                set_all(vm, a, 1, &["source", "family", "character", "when"])
            }),
            ("getFamily", "", get!("family")),
            ("getType", "", get!("kind")),
            ("getCode", "", get!("code")),
            ("getKeyChar", "", get!("character")),
            ("getModifiers", "", get!("modifiers")),
            ("getWhen", "", get!("when")),
            ("isShiftDown", "", no),
            ("isControlDown", "", no),
            ("isMetaDown", "", no),
            ("isAltDown", "", no),
        ],
    ),
];

const ARROWS: [i32; 4] = [37, 38, 39, 40];
const COLOURED: [i32; 4] = [403, 404, 405, 406];
const DIGITS: [i32; 10] = [48, 49, 50, 51, 52, 53, 54, 55, 56, 57];

fn add_keys(vm: &mut Vm, repository: Ref, codes: &[i32]) -> Outcome {
    let events = vm.field_ref(repository, "events");
    for code in codes {
        for kind in [KEY_PRESSED, crate::player::KEY_RELEASED] {
            let fields = [("source", Value::Ref(repository)), ("family", Value::Int(1)), ("kind", Value::Int(kind)), ("code", Value::Int(*code))];
            let event = vm.make("org/dvb/event/UserEvent", &fields)?;
            vm.call(events, "add", "(Ljava/lang/Object;)Z", &[Value::Ref(event)])?;
        }
    }
    Ok(Value::Nothing)
}

fn forget_keys(vm: &mut Vm, repository: Ref, codes: &[i32], kind: Option<i32>) -> Outcome {
    let events = vm.field_ref(repository, "events");
    let mut kept = super::util::items_of(vm, events)?;
    kept.retain(|event| !codes.contains(&vm.field_int(*event, "code")) || kind.is_some_and(|kind| vm.field_int(*event, "kind") != kind));
    let events = super::util::new_list(vm, kept)?;
    vm.set_field(repository, "events", Value::Ref(events));
    Ok(Value::Nothing)
}

/// The repository is copied; what is done to it later changes nothing.
fn listen_for_keys(vm: &mut Vm, listener: Ref, repository: Ref, exclusive: bool) -> Outcome<()> {
    if listener.is_null() || repository.is_null() {
        return raise(Exc::NullPointer, "");
    }
    let events = vm.field_ref(repository, "events");
    let keys = super::util::items_of(vm, events)?
        .into_iter()
        .map(|event| crate::player::KeyWish { kind: vm.field_int(event, "kind"), code: vm.field_int(event, "code") })
        .collect();
    let app = vm.current.app;
    vm.player.subscribe(crate::player::Subscriber { app, topic: Topic::Keys, listener, keys, exclusive });
    Ok(())
}

fn property(vm: &mut Vm, kind: i32) -> Outcome {
    vm.make("org/blurayx/s3d/ui/S3DProperty", &[("kind", Value::Int(kind))]).map(Value::Ref)
}

pub(super) const STATICS: Statics = &[(
    "org/blurayx/s3d/ui/S3DProperty",
    &[
        ("TWOD_OUTPUT", |vm, _| property(vm, 1)),
        ("ONE_PLANE", |vm, _| property(vm, 2)),
        ("TWO_PLANES", |vm, _| property(vm, 3)),
        ("STEREOSCOPIC_OUTPUT", |vm, _| property(vm, 4)),
    ],
)];
