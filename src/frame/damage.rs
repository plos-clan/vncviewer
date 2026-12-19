use smallvec::SmallVec;

pub(crate) trait Region: Copy {
    fn join(self, other: Self) -> (Self, f32);
}

#[derive(Clone)]
pub(crate) struct Damage<R> {
    pub(crate) regions: SmallVec<[R; 8]>,
}

impl<R> Default for Damage<R> {
    fn default() -> Self {
        Self {
            regions: SmallVec::new(),
        }
    }
}

impl<R> From<R> for Damage<R> {
    fn from(region: R) -> Self {
        Self {
            regions: smallvec::smallvec![region],
        }
    }
}

impl<R: Region> Damage<R> {
    pub(crate) fn add(&mut self, mut rect: R) {
        let mut min_cost = f32::INFINITY;
        let mut closest = 0;
        let mut i = 0;
        while i < self.regions.len() {
            let (union, cost) = self.regions[i].join(rect);
            if cost <= 0.0 {
                rect = union;
                self.regions.swap_remove(i);
                continue;
            }
            if cost < min_cost {
                min_cost = cost;
                closest = i;
            }
            i += 1;
        }
        if self.regions.len() == self.regions.inline_size() {
            rect = self.regions.swap_remove(closest).join(rect).0;
        }
        self.regions.push(rect);
    }
}
