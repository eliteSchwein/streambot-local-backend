use opencv::{
    core::{Mat, Point2f, Rect, Size, TermCriteria, Vector},
    imgproc,
    prelude::*,
    video,
};
opencv::opencv_branch_4! { use opencv::imgproc::good_features_to_track_def; }
opencv::opencv_branch_5! { use opencv::features::good_features_to_track_def; }
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Kind {
    Face,
    Plate,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Face => "face",
            Self::Plate => "plate",
        }
    }
    fn hold(self) -> Duration {
        Duration::from_secs(match self {
            Self::Face => 4,
            Self::Plate => 2,
        })
    }
    pub fn padding(self) -> f32 {
        match self {
            Self::Face => 0.30,
            Self::Plate => 0.20,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Box2 {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
}

impl Box2 {
    pub fn new(x1: f32, y1: f32, x2: f32, y2: f32) -> Self {
        Self { x1, y1, x2, y2 }
    }
    fn area(self) -> f32 {
        (self.x2 - self.x1).max(0.0) * (self.y2 - self.y1).max(0.0)
    }

    pub fn iou(self, other: Self) -> f32 {
        let intersection = Self::new(
            self.x1.max(other.x1),
            self.y1.max(other.y1),
            self.x2.min(other.x2),
            self.y2.min(other.y2),
        )
        .area();
        if intersection == 0.0 {
            return 0.0;
        }
        intersection / (self.area() + other.area() - intersection)
    }

    fn translated(self, x: f32, y: f32) -> Self {
        Self::new(self.x1 + x, self.y1 + y, self.x2 + x, self.y2 + y)
    }

    fn expanded(self, x: f32, y: f32) -> Self {
        Self::new(self.x1 - x, self.y1 - y, self.x2 + x, self.y2 + y)
    }

    fn scaled(self, ratio: f32) -> Self {
        Self::new(
            self.x1 * ratio,
            self.y1 * ratio,
            self.x2 * ratio,
            self.y2 * ratio,
        )
    }

    pub fn rect(self, size: Size, padding: f32) -> Option<Rect> {
        let bounds = self.expanded((self.x2 - self.x1) * padding, (self.y2 - self.y1) * padding);
        if ![bounds.x1, bounds.y1, bounds.x2, bounds.y2]
            .into_iter()
            .all(f32::is_finite)
        {
            return None;
        }
        let x1 = (bounds.x1.floor() as i32).clamp(0, size.width);
        let y1 = (bounds.y1.floor() as i32).clamp(0, size.height);
        let x2 = (bounds.x2.ceil() as i32).clamp(0, size.width);
        let y2 = (bounds.y2.ceil() as i32).clamp(0, size.height);
        (x2 > x1 && y2 > y1).then(|| Rect::new(x1, y1, x2 - x1, y2 - y1))
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Detection {
    pub bounds: Box2,
    pub confidence: Option<f32>,
}

pub(super) fn nms(mut detections: Vec<Detection>, overlap: f32) -> Vec<Detection> {
    detections.retain(|detection| detection.bounds.area() > 0.0);
    detections.sort_by(|a, b| {
        b.confidence
            .unwrap_or_default()
            .total_cmp(&a.confidence.unwrap_or_default())
    });
    let mut result: Vec<Detection> = Vec::new();
    for detection in detections {
        if result
            .iter()
            .all(|other| other.bounds.iou(detection.bounds) <= overlap)
        {
            result.push(detection);
        }
    }
    result
}

struct Track {
    kind: Kind,
    detection: Detection,
    points: Vector<Point2f>,
    detected: Instant,
    last_flow: Instant,
    velocity: Point2f,
}

pub(super) struct Tracker {
    scale: f32,
    size: Size,
    history: VecDeque<(u64, Mat)>,
    tracks: Vec<Track>,
}

const FRESH: Duration = Duration::from_millis(750);
const FLOW_GRACE: Duration = Duration::from_millis(1500);
const MAX_FACE_TRACK: Duration = Duration::from_secs(20);

impl Tracker {
    pub fn new(size: Size) -> Self {
        let scale = (480.0 / size.width as f32).min(1.0);
        Self {
            scale,
            size: Size::new(
                (size.width as f32 * scale) as i32,
                ((size.height as f32 * scale) as i32).max(1),
            ),
            history: VecDeque::new(),
            tracks: Vec::new(),
        }
    }

    pub fn update(
        &mut self,
        frame: &Mat,
        id: u64,
        detections: Vec<(Kind, u64, Vec<Detection>)>,
    ) -> opencv::Result<Vec<(Kind, Detection, bool)>> {
        let mut small = Mat::default();
        imgproc::resize(frame, &mut small, self.size, 0.0, 0.0, imgproc::INTER_AREA)?;
        let mut gray = Mat::default();
        imgproc::cvt_color_def(&small, &mut gray, imgproc::COLOR_BGR2GRAY)?;
        let now = Instant::now();

        if let Some((_, previous)) = self.history.back() {
            for track in &mut self.tracks {
                let (points, shift) = flow(previous, &gray, &track.points, self.scale)?;
                if points.len() >= 4 {
                    track.detection.bounds = track.detection.bounds.translated(shift.x, shift.y);
                    track.last_flow = now;
                }
                track.points = points;
                if track.points.len() < 8
                    && (track.last_flow == now || now.duration_since(track.detected) < FRESH)
                {
                    track.points = points_in(&gray, track.detection.bounds.scaled(self.scale))?;
                }
                track.velocity.x = (track.velocity.x + shift.x) * 0.5;
                track.velocity.y = (track.velocity.y + shift.y) * 0.5;
            }
        }

        for (kind, source_id, detections) in detections {
            let previous = self
                .history
                .iter()
                .find(|(id, _)| *id == source_id)
                .map(|(_, frame)| frame);
            for mut detection in detections {
                let mut velocity = Point2f::default();
                let mut points = Vector::new();
                if let Some(previous) = previous {
                    let features = points_in(previous, detection.bounds.scaled(self.scale))?;
                    let (moved, shift) = flow(previous, &gray, &features, self.scale)?;
                    detection.bounds = detection.bounds.translated(shift.x, shift.y);
                    let age = id.saturating_sub(source_id).max(1) as f32;
                    velocity = Point2f::new(shift.x / age, shift.y / age);
                    points = moved;
                }
                if points.len() < 4 {
                    points = points_in(&gray, detection.bounds.scaled(self.scale))?;
                }
                self.tracks.retain(|track| {
                    track.kind != kind || track.detection.bounds.iou(detection.bounds) < 0.3
                });
                self.tracks.push(Track {
                    kind,
                    detection,
                    points,
                    detected: now,
                    last_flow: now,
                    velocity,
                });
            }
        }

        self.tracks.retain(|track| {
            let age = now.duration_since(track.detected);
            age < track.kind.hold()
                || (track.kind == Kind::Face
                    && age < MAX_FACE_TRACK
                    && track.points.len() >= 4
                    && now.duration_since(track.last_flow) < FLOW_GRACE)
        });
        self.history.push_back((id, gray));
        if self.history.len() > 90 {
            self.history.pop_front();
        }

        Ok(self
            .tracks
            .iter()
            .map(|track| {
                let mut detection = track.detection;
                detection.bounds = detection
                    .bounds
                    .expanded(3.0 * track.velocity.x.abs(), 3.0 * track.velocity.y.abs());
                let tracking =
                    track.kind == Kind::Face && now.duration_since(track.detected) >= FRESH;
                if tracking {
                    detection.confidence = None;
                }
                (track.kind, detection, tracking)
            })
            .collect())
    }
}

fn points_in(gray: &Mat, bounds: Box2) -> opencv::Result<Vector<Point2f>> {
    let Some(rect) = bounds
        .rect(gray.size()?, 0.0)
        .filter(|rect| rect.width >= 2 && rect.height >= 2)
    else {
        return Ok(Vector::new());
    };
    let crop = Mat::roi(gray, rect)?;
    let mut features: Vector<Point2f> = Vector::new();
    good_features_to_track_def(&crop, &mut features, 30, 0.01, 2.0)?;
    if features.len() >= 4 {
        return Ok(features
            .iter()
            .map(|p| Point2f::new(p.x + rect.x as f32, p.y + rect.y as f32))
            .collect());
    }
    Ok((0..4)
        .flat_map(|row| {
            (0..4).map(move |col| {
                Point2f::new(
                    rect.x as f32 + col as f32 * (rect.width - 1) as f32 / 3.0,
                    rect.y as f32 + row as f32 * (rect.height - 1) as f32 / 3.0,
                )
            })
        })
        .collect())
}

fn flow(
    previous: &Mat,
    current: &Mat,
    points: &Vector<Point2f>,
    scale: f32,
) -> opencv::Result<(Vector<Point2f>, Point2f)> {
    let no_match = || (Vector::new(), Point2f::default());
    if points.len() < 4 {
        return Ok(no_match());
    }
    let calculate = |a: &Mat,
                     b: &Mat,
                     input: &Vector<Point2f>|
     -> opencv::Result<(Vector<Point2f>, Vector<u8>)> {
        let mut output = Vector::new();
        let mut status = Vector::new();
        let mut errors: Vector<f32> = Vector::new();
        video::calc_optical_flow_pyr_lk(
            a,
            b,
            input,
            &mut output,
            &mut status,
            &mut errors,
            Size::new(21, 21),
            4,
            TermCriteria::new(3, 20, 0.03)?,
            0,
            1e-4,
        )?;
        Ok((output, status))
    };
    let (moved, found) = calculate(previous, current, points)?;
    let (back, back_found) = calculate(current, previous, &moved)?;
    let good: Vec<_> = points
        .iter()
        .zip(moved.iter())
        .zip(back.iter())
        .zip(found.iter().zip(back_found.iter()))
        .filter_map(|(((p, next), roundtrip), (found, back_found))| {
            (found != 0 && back_found != 0 && (roundtrip.x - p.x).hypot(roundtrip.y - p.y) < 1.5)
                .then_some((next, Point2f::new(next.x - p.x, next.y - p.y)))
        })
        .collect();
    if good.len() < 4.max(points.len() / 4) {
        return Ok(no_match());
    }
    let median = |component: fn(Point2f) -> f32| {
        let mut values: Vec<_> = good.iter().map(|(_, delta)| component(*delta)).collect();
        values.sort_by(f32::total_cmp);
        (values[(values.len() - 1) / 2] + values[values.len() / 2]) * 0.5
    };
    let (x, y) = (median(|p| p.x), median(|p| p.y));
    let limit = 2.0f32.max(current.rows().min(current.cols()) as f32 * 0.015);
    let consistent: Vector<Point2f> = good
        .into_iter()
        .filter_map(|(point, delta)| ((delta.x - x).hypot(delta.y - y) < limit).then_some(point))
        .collect();
    if consistent.len() < 4
        || x.hypot(y) / scale > 12.0f32.max(current.cols() as f32 * 0.04 / scale)
    {
        return Ok(no_match());
    }
    Ok((consistent, Point2f::new(x / scale, y / scale)))
}
