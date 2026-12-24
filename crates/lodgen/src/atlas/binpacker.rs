#[derive(Clone, Debug, PartialEq)]
pub struct BinBlock {
    pub index: usize,
    pub w: u32,
    pub h: u32,
    pub x: u32,
    pub y: u32,
    pub fit: bool,
}

pub struct BinPacker {
    pub width: u32,
    pub height: u32,
    pub padding_x: u32,
    pub padding_y: u32,
}

struct Node {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    /// `(right, down)` once a block occupies the node.
    children: Option<(usize, usize)>,
}

impl BinPacker {
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, height, padding_x: 0, padding_y: 0 }
    }

    /// Guillotine first fit, largest side first; unplaced blocks keep their previous position and `fit`.
    pub fn fit(&self, blocks: &mut Vec<BinBlock>) -> bool {
        blocks.sort_by_key(|b| std::cmp::Reverse(b.w.max(b.h)));
        let mut nodes = vec![Node { x: 0, y: 0, w: self.width, h: self.height, children: None }];
        let mut all = true;
        for block in blocks.iter_mut() {
            let Some(i) = find(&nodes, block.w, block.h) else {
                all = false;
                continue;
            };
            let (x, y, w, h) = (nodes[i].x, nodes[i].y, nodes[i].w, nodes[i].h);
            let right = Node {
                x: x + block.w + self.padding_x,
                y,
                w: w.saturating_sub(block.w + self.padding_x),
                h: block.h,
                children: None,
            };
            let down = Node { x, y: y + block.h + self.padding_y, w, h: h.saturating_sub(block.h + self.padding_y), children: None };
            nodes[i].children = Some((nodes.len(), nodes.len() + 1));
            nodes.extend([right, down]);
            (block.x, block.y, block.fit) = (x, y, true);
        }
        all
    }
}

/// Depth first, right before down; an explicit stack, since the tree is as deep as the block count.
fn find(nodes: &[Node], w: u32, h: u32) -> Option<usize> {
    let mut stack = vec![0];
    while let Some(i) = stack.pop() {
        let node = &nodes[i];
        match node.children {
            Some((right, down)) => stack.extend([down, right]),
            None if w <= node.w && h <= node.h => return Some(i),
            None => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocks(sizes: &[(u32, u32)]) -> Vec<BinBlock> {
        sizes.iter().enumerate().map(|(index, &(w, h))| BinBlock { index, w, h, x: 0, y: 0, fit: false }).collect()
    }

    fn placed(blocks: &[BinBlock]) -> Vec<(usize, u32, u32, bool)> {
        blocks.iter().map(|b| (b.index, b.x, b.y, b.fit)).collect()
    }

    #[test]
    fn overflow_leaves_unplaced_blocks_untouched() {
        let mut b = blocks(&[(3000, 3000); 3]);
        assert!(!BinPacker::new(4096, 4096).fit(&mut b));
        assert_eq!(placed(&b), [(0, 0, 0, true), (1, 0, 0, false), (2, 0, 0, false)]);
    }

    #[test]
    fn ties_keep_input_order_and_the_down_branch_is_used() {
        let mut b = blocks(&[(128, 128), (256, 256), (256, 64)]);
        assert!(BinPacker::new(4096, 4096).fit(&mut b));
        assert_eq!(placed(&b), [(1, 0, 0, true), (2, 256, 0, true), (0, 256, 64, true)]);
    }
}
