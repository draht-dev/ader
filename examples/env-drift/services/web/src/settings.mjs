const { SESSION_SECRET } = process.env;

export const settings = {
  session_secret: SESSION_SECRET,
  feature_gift_cards: process.env.FEATURE_GIFT_CARDS,
};
